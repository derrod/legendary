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
use crate::lfs::eos::{eos_overlay_app, query_registry_entries};
use crate::lfs::egl::EPCLFS;
use crate::lfs::lgndry::LGDLFS;
use crate::lfs::utils::{delete_folder, get_dir_size, LockedJSONData, delete_filelist};
use crate::lfs::wine_helpers::{case_insensitive_path_search, get_shell_folders, read_registry};
use crate::models::chunk::Chunk;
use crate::models::config::LGDConf;
use crate::models::egl::EGLManifest;
use crate::models::game::{Achievements, Game, GameAsset, InstalledGame, LaunchParameters, SaveGameFile, SaveGameStatus, Sidecar};
use crate::models::manifest::{Manifest, ManifestComparison};
use crate::models::json_manifest::JSONManifest;
use crate::models::downloading::{AnalysisResult, ConditionCheckResult};
use crate::downloader::mp::manager::DLManager;
use crate::lfs::utils::clean_filename;
use crate::utils::game_workarounds::{is_opt_enabled, get_exe_override};
use crate::utils::egl_crypt::decrypt_epic_data;
use crate::utils::env::is_windows_mac_or_pyi;
use crate::utils::game_workarounds::update_workarounds;
use crate::utils::savegame_helper::SaveGameHelper;
use crate::utils::selective_dl::get_sdl_appname;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{anyhow, bail, Result};
use sha1::{Digest, Sha1};
use base64::{engine::general_purpose, Engine as _};
use log::{debug, error, info, warn};
use reqwest::blocking::Client;
use reqwest::cookie::CookieStore;
use reqwest::header::HeaderValue;
use reqwest::StatusCode;
use serde_json::{json, Map, Value};
use uuid::Uuid;
use url::Url;
use hex;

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
            // Deviation: Python propagates egl_sync exceptions out of
            // get_installed_list; the Rust signature cannot, so errors are
            // logged instead (section 6).
            if let Err(e) = self.egl_sync(None) {
                warn!("EGL sync failed: {:?}", e);
            }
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
            // Deviation: see get_installed_list; egl_sync errors are logged
            // because the Rust signature cannot propagate them (section 6).
            if let Err(e) = self.egl_sync(Some(app_name)) {
                warn!("EGL sync failed: {:?}", e);
            }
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

// ===================================================================
// Section 5 (task-10): core.py:1359-1884 - game status queries,
// manifest loading, CDN/download preparation, install/uninstall.
// ===================================================================

impl LegendaryCore {
    /// Port of Python is_offline_game (core.py:1359-1360).
    pub fn is_offline_game(&self, app_name: &str) -> bool {
        config_getbool(&self.lgd.config, app_name, "offline", false)
    }

    /// Port of Python is_noupdate_game (core.py:1362-1363).
    pub fn is_noupdate_game(&self, app_name: &str) -> bool {
        config_getbool(&self.lgd.config, app_name, "skip_update_check", false)
    }

    /// Port of Python is_latest (core.py:1365-1372).
    ///
    /// Deviation: Python raises ValueError when the app is not in the asset
    /// list; the port returns an anyhow error with the same message.
    pub fn is_latest(&mut self, app_name: &str) -> Result<bool> {
        let installed = self
            .get_installed_game(app_name, true)
            .ok_or_else(|| anyhow!("Game {} is not installed", app_name))?;

        let assets = self.get_assets(true, None)?;
        for ass in &assets {
            if ass.app_name == app_name {
                return Ok(ass.build_version == installed.version);
            }
        }
        // if we get here something is very wrong
        Err(anyhow!("Could not find {} in asset list!", app_name))
    }

    /// Port of Python is_installed (core.py:1374-1375).
    ///
    /// Replaces the temporary stub. Delegates to _is_installed which uses
    /// the raw (non-syncing) installed-game lookup.
    pub fn is_installed(&mut self, app_name: &str) -> bool {
        self._is_installed(app_name)
    }

    /// Port of Python _is_installed (core.py:1377-1378).
    fn _is_installed(&mut self, app_name: &str) -> bool {
        self._get_installed_game(app_name).is_some()
    }

    /// Port of Python is_dlc (core.py:1380-1384).
    ///
    /// Deviation: Python raises ValueError('Game unknown!') when the game
    /// meta is missing; the port returns an anyhow error.
    pub fn is_dlc(&self, app_name: &str) -> Result<bool> {
        match self.lgd.get_game_meta(app_name) {
            Some(meta) => Ok(meta.is_dlc()),
            None => Err(anyhow!("Game unknown!")),
        }
    }

    /// Port of Python load_manifest (core.py:1386-1391, staticmethod).
    ///
    /// Dispatches on a leading byte: JSON manifests (starting with '{') are
    /// parsed via JSONManifest::read_all, binary manifests via
    /// Manifest::read_all. Both branches return Manifest, so no enum or
    /// conversion is needed - JSONManifest::read_all already produces a
    /// Manifest (see src/models/json_manifest.rs:80).
    fn load_manifest(data: &[u8]) -> Result<Manifest> {
        if data.first() == Some(&b'{') {
            JSONManifest::read_all(data)
        } else {
            Manifest::read_all(data)
        }
    }

    /// Port of Python get_installed_manifest (core.py:1393-1396).
    ///
    /// Returns the raw manifest bytes and the base URLs from the installed
    /// game entry. The manifest may be None if the file is missing.
    pub fn get_installed_manifest(
        &mut self,
        app_name: &str,
    ) -> Result<(Option<Vec<u8>>, Vec<String>)> {
        let igame = self
            ._get_installed_game(app_name)
            .ok_or_else(|| anyhow!("Game {} is not installed", app_name))?;
        let old_bytes = self
            .lgd
            .load_manifest(app_name, &igame.version, Some(&igame.platform))?;
        Ok((old_bytes, igame.base_urls))
    }

    /// Port of Python get_cdn_urls (core.py:1398-1422).
    ///
    /// Fetches the manifest response from the EGS API and extracts the CDN
    /// manifest URLs, base URLs, manifest hash, preload flag, and secrets.
    ///
    /// Deviation: Python passes no label to get_game_manifest (the EGS
    /// client uses its default); the Rust EPCAPI::get_game_manifest requires
    /// an explicit label, so "Live" is passed (matching the existing
    /// get_assets call site at core.rs:1265).
    pub fn get_cdn_urls(
        &self,
        game: &Game,
        platform: &str,
    ) -> Result<(Vec<String>, Vec<String>, String, bool, HashMap<String, String>)> {
        let namespace = game
            .namespace()
            .ok_or_else(|| anyhow!("Game {} has no namespace", game.app_name))?;
        let catalog_item_id = game
            .catalog_item_id()
            .ok_or_else(|| anyhow!("Game {} has no catalog item id", game.app_name))?;

        let m_api_r = self.egs.get_game_manifest(
            &namespace,
            &catalog_item_id,
            &game.app_name,
            platform,
            "Live",
        )?;

        // never seen this outside the launcher itself, but if it happens: PANIC!
        let elements = m_api_r
            .get("elements")
            .and_then(Value::as_array)
            .ok_or_else(|| anyhow!("Manifest response has no elements"))?;
        if elements.len() > 1 {
            bail!("Manifest response has more than one element!");
        }
        let element = elements
            .first()
            .ok_or_else(|| anyhow!("Manifest response has no elements"))?;

        let manifest_hash = element
            .get("hash")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("Manifest element has no hash"))?;
        let manifest_is_preloaded: bool = element
            .get("isPreloaded")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let manifest_secrets: HashMap<String, String> = element
            .get("secrets")
            .and_then(Value::as_object)
            .map(|obj| {
                obj.iter()
                    .filter_map(|(k, v)| {
                        v.as_str().map(|s| (k.clone(), s.to_string()))
                    })
                    .collect()
            })
            .unwrap_or_default();

        let mut base_urls: Vec<String> = Vec::new();
        let mut manifest_urls: Vec<String> = Vec::new();

        let manifests = element
            .get("manifests")
            .and_then(Value::as_array)
            .ok_or_else(|| anyhow!("Manifest element has no manifests array"))?;

        for manifest in manifests {
            let uri = manifest
                .get("uri")
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow!("Manifest entry has no uri"))?;
            // rpartition('/')[0] - everything before the last '/'
            let base_url = uri.rsplit_once('/').map(|(before, _)| before).unwrap_or("");
            if !base_urls.iter().any(|u| u == base_url) {
                base_urls.push(base_url.to_string());
            }

            if let Some(query_params) = manifest.get("queryParams").and_then(Value::as_array) {
                let params: Vec<String> = query_params
                    .iter()
                    .filter_map(|p| {
                        let name = p.get("name").and_then(Value::as_str)?;
                        let value = p.get("value").and_then(Value::as_str)?;
                        Some(format!("{}={}", name, value))
                    })
                    .collect();
                manifest_urls.push(format!("{}?{}", uri, params.join("&")));
            } else {
                manifest_urls.push(uri.to_string());
            }
        }

        Ok((
            manifest_urls,
            base_urls,
            manifest_hash.to_string(),
            manifest_is_preloaded,
            manifest_secrets,
        ))
    }

    /// Port of Python get_cdn_manifest (core.py:1424-1453).
    ///
    /// Downloads the manifest from the CDN URLs returned by get_cdn_urls,
    /// trying each URL in order until one succeeds. Verifies the SHA1 hash.
    ///
    /// Deviation: Python uses unauth_session.get with a 10-second timeout;
    /// the Rust unauth_get has no per-request timeout (the client default
    /// applies). The Python for/else is mirrored with a loop + flag.
    pub fn get_cdn_manifest(
        &self,
        game: &Game,
        platform: &str,
        disable_https: bool,
    ) -> Result<(Vec<u8>, Vec<String>, bool, HashMap<String, String>)> {
        let (mut manifest_urls, base_urls, manifest_hash, manifest_is_preloaded, manifest_secrets) =
            self.get_cdn_urls(game, platform)?;

        if manifest_urls.is_empty() {
            bail!("No manifest URLs returned by API");
        }

        if disable_https {
            manifest_urls = manifest_urls
                .iter()
                .map(|url| url.replace("https://", "http://"))
                .collect();
        }

        let mut manifest_bytes: Option<Vec<u8>> = None;
        let mut last_status: u16 = 0;

        for url in &manifest_urls {
            debug!("Trying to download manifest from {:?}...", url);
            match self.egs.unauth_get(url) {
                Ok((status, content)) => {
                    last_status = status;
                    if status == 200 {
                        manifest_bytes = Some(content);
                        break;
                    } else {
                        warn!(
                            "Unable to download manifest from {:?} (status: {}), trying next URL...",
                            url::Url::parse(url)
                                .map(|u| u.host_str().unwrap_or("").to_string())
                                .unwrap_or_default(),
                            status
                        );
                    }
                }
                Err(e) => {
                    warn!(
                        "Unable to download manifest from {:?} (Exception: {:?}), trying next URL...",
                        url::Url::parse(url)
                            .map(|u| u.host_str().unwrap_or("").to_string())
                            .unwrap_or_default(),
                        e
                    );
                }
            }
        }

        let manifest_bytes = manifest_bytes.ok_or_else(|| {
            anyhow!(
                "Unable to get manifest from any CDN URL, last result: {}",
                last_status
            )
        })?;

        // Verify SHA1 hash
        let mut hasher = Sha1::new();
        hasher.update(&manifest_bytes);
        let digest = hasher.finalize();
        let hash_hex = hex::encode(digest);
        if hash_hex != manifest_hash {
            bail!("Manifest sha hash mismatch!");
        }

        Ok((manifest_bytes, base_urls, manifest_is_preloaded, manifest_secrets))
    }

    /// Port of Python get_uri_manifest (core.py:1455-1466).
    ///
    /// Downloads a manifest from a URI (HTTP) or reads it from a local file.
    /// Returns the manifest bytes and base URLs (empty for local files).
    pub fn get_uri_manifest(&self, uri: &str) -> Result<(Vec<u8>, Vec<String>)> {
        if uri.starts_with("http") {
            let (status, content) = self.egs.unauth_get(uri)?;
            if status != 200 {
                bail!("Failed to download manifest from {}: status {}", uri, status);
            }
            // Derive base URL from the URI (rpartition('/')[0])
            let base_urls = vec![
                uri.rsplit_once('/')
                    .map(|(before, _)| before)
                    .unwrap_or("")
                    .to_string(),
            ];
            Ok((content, base_urls))
        } else {
            let data = std::fs::read(uri)
                .map_err(|e| anyhow!("Failed to read manifest file {}: {}", uri, e))?;
            Ok((data, Vec::new()))
        }
    }

    /// Port of Python get_delta_manifest (core.py:1468-1474).
    ///
    /// Fetches an optimized delta manifest from the CDN. Returns None if
    /// the build IDs are the same or the delta is not available.
    pub fn get_delta_manifest(
        &self,
        base_url: &str,
        old_build_id: &str,
        new_build_id: &str,
    ) -> Result<Option<Vec<u8>>> {
        if old_build_id == new_build_id {
            return Ok(None);
        }

        let url = format!(
            "{}/Deltas/{}/{}.delta",
            base_url, new_build_id, old_build_id
        );
        let (status, content) = self.egs.unauth_get(&url)?;
        if status == 200 {
            Ok(Some(content))
        } else {
            Ok(None)
        }
    }

    /// Port of Python prepare_download (core.py:1476-1702).
    ///
    /// Prepares a download by loading/parsing manifests, determining the
    /// install path, creating a DLManager, running analysis, and building
    /// the InstalledGame metadata. Returns the DLManager, analysis result,
    /// and the installed-game entry to be persisted after a successful
    /// download.
    ///
    /// Deviations:
    /// - Python uses a Queue for status updates; the Rust DLManager uses a
    ///   crossbeam Sender. The caller provides an optional Sender.
    /// - Python filter arguments accept a string or list; the port takes
    ///   Option<Vec<String>>.
    /// - Python returns (DLManager, AnalysisResult, InstalledGame); the type
    ///   annotation says ManifestMeta but the code returns InstalledGame.
    #[allow(clippy::too_many_arguments)]
    pub fn prepare_download(
        &mut self,
        game: &mut Game,
        base_game: Option<&Game>,
        base_path: &str,
        max_shm: i64,
        max_workers: usize,
        force: bool,
        disable_patching: bool,
        game_folder: &str,
        override_manifest: &str,
        override_old_manifest: &str,
        override_base_url: &str,
        platform: &str,
        file_prefix_filter: Option<Vec<String>>,
        file_exclude_filter: Option<Vec<String>>,
        file_install_tag: Option<Vec<String>>,
        dl_optimizations: bool,
        dl_timeout: f64,
        repair: bool,
        repair_use_latest: bool,
        disable_delta: bool,
        override_delta_manifest: &str,
        egl_guid: &str,
        preferred_cdn: Option<&str>,
        disable_https: bool,
        bind_ip: Option<&str>,
        status_q: Option<std::sync::mpsc::Sender<crate::models::downloading::UIUpdate>>,
    ) -> Result<(DLManager, AnalysisResult, InstalledGame)> {
        // --- load old manifest (core.py:1488-1504) ---
        let mut old_manifest: Option<Manifest> = None;

        if !override_old_manifest.is_empty() {
            info!("Overriding old manifest with {:?}", override_old_manifest);
            let (old_bytes, _) = self.get_uri_manifest(override_old_manifest)?;
            old_manifest = Some(Self::load_manifest(&old_bytes)?);
        } else if !disable_patching && !force && self.is_installed(&game.app_name) {
            let (old_bytes, base_urls) = self.get_installed_manifest(&game.app_name)?;
            if !base_urls.is_empty() && game.base_urls.is_empty() {
                game.base_urls = base_urls;
            }

            if old_bytes.is_none() {
                error!("Could not load old manifest, patching will not work!");
            } else {
                old_manifest = Some(Self::load_manifest(&old_bytes.unwrap())?);
            }
        }

        let mut base_urls = game.base_urls.clone();

        // --- disable_https config (core.py:1509-1510) ---
        let disable_https = disable_https
            || config_getbool(&self.lgd.config, "Legendary", "disable_https", false);

        // --- get new manifest (core.py:1512-1525) ---
        let mut manifest_secrets: HashMap<String, String> = HashMap::new();
        let new_manifest_data;

        if !override_manifest.is_empty() {
            info!("Overriding manifest with {:?}", override_manifest);
            let (data, _base_urls) = self.get_uri_manifest(override_manifest)?;
            // FIXME: Populate manifest secrets
            manifest_secrets = HashMap::new();
            // if override manifest has a base URL use that instead
            if !_base_urls.is_empty() {
                base_urls = _base_urls;
            }
            new_manifest_data = data;
        } else {
            let (data, bu, _, secrets) =
                self.get_cdn_manifest(game, platform, disable_https)?;
            // overwrite base urls in metadata with current ones to avoid using old/dead CDNs
            base_urls = bu;
            game.base_urls = base_urls.clone();
            // save base urls to game metadata
            self.lgd.set_game_meta(&game.app_name, game)?;
            manifest_secrets = secrets;
            new_manifest_data = data;
        }

        // --- parse and decrypt manifest (core.py:1527-1536) ---
        info!("Parsing game manifest...");
        let mut new_manifest = Self::load_manifest(&new_manifest_data)?;
        if !new_manifest.decrypt(&manifest_secrets) {
            bail!("Decrypting manifest failed, key was missing, preloading isnt implemented yet");
        }

        debug!("Base urls: {:?}", base_urls);
        // save manifest with version name as well for testing/downgrading/etc.
        // (build_version extracted first: save_manifest needs &mut new_manifest)
        let build_version = new_manifest.meta.build_version.clone();
        self.lgd.save_manifest(
            &game.app_name,
            &mut new_manifest,
            &build_version,
            Some(platform),
        )?;

        // --- delta manifest (core.py:1538-1557) ---
        let mut disable_delta = disable_delta;
        if (!override_old_manifest.is_empty() || !override_manifest.is_empty())
            && override_delta_manifest.is_empty()
        {
            disable_delta = true;
        }
        if let (Some(ref mut old_m), Some(ref mut new_m)) = (&mut old_manifest, Some(&mut new_manifest)) {
            if old_m.meta.build_id() == new_m.meta.build_id() {
                disable_delta = true;
            }
        }
        if old_manifest.is_some() && !disable_delta {
            let delta_manifest_data = if !override_delta_manifest.is_empty() {
                info!("Overriding delta manifest with {:?}", override_delta_manifest);
                let (data, _) = self.get_uri_manifest(override_delta_manifest)?;
                Some(data)
            } else {
                self.get_delta_manifest(
                    &base_urls[0],
                    old_manifest.as_mut().unwrap().meta.build_id(),
                    &new_manifest.meta.build_id(),
                )?
            };
            if let Some(data) = delta_manifest_data {
                let delta_manifest = Self::load_manifest(&data)?;
                info!(
                    "Using optimized delta manifest to upgrade from build {:?} to {:?}...",
                    old_manifest.as_mut().unwrap().meta.build_id(),
                    new_manifest.meta.build_id()
                );
                new_manifest.apply_delta_manifest(&delta_manifest);
            } else {
                debug!("No Delta manifest received from CDN.");
            }
        }

        // --- determine install path (core.py:1559-1601) ---
        let app_name_for_path = if let Some(bg) = base_game {
            bg.app_name.as_str()
        } else {
            game.app_name.as_str()
        };
        let igame = self.get_installed_game(app_name_for_path, true);
        let mut install_path: String;

        if let Some(ref ig) = igame {
            install_path = ig.install_path.clone();
            // make sure to re-use the epic guid we assigned on first install
            if !game.is_dlc() && !ig.egl_guid.is_empty() {
                // egl_guid = ig.egl_guid  (handled below via mutable binding)
            }
        } else {
            let mut game_folder = game_folder.to_string();
            if game_folder.is_empty() {
                if game.is_dlc() {
                    if let Some(bg) = base_game {
                        game_folder = bg
                            .metadata
                            .get("customAttributes")
                            .and_then(|ca| ca.get("FolderName"))
                            .and_then(|fn_| fn_.get("value"))
                            .and_then(Value::as_str)
                            .unwrap_or(&bg.app_name)
                            .to_string();
                    }
                } else {
                    game_folder = game
                        .metadata
                        .get("customAttributes")
                        .and_then(|ca| ca.get("FolderName"))
                        .and_then(|fn_| fn_.get("value"))
                        .and_then(Value::as_str)
                        .unwrap_or(&game.app_name)
                        .to_string();
                }
            }

            let mut base_path_owned = base_path.to_string();
            if base_path_owned.is_empty() {
                base_path_owned = self.get_default_install_dir(platform).to_string_lossy().to_string();

                if platform == "Mac" {
                    // if we're on mac and the path to the binary does not start with
                    // <something>.app, treat it as if it were a Windows game instead
                    // and install it to the default folder.
                    let all_app = new_manifest.file_manifest_list.elements.iter().all(|fm| {
                        let first_seg = fm.filename.split('/').next().unwrap_or("");
                        first_seg.to_lowercase().contains(".app")
                    });
                    if all_app {
                        // If it is a .app omit the game folder
                        game_folder = String::new();
                    } else {
                        base_path_owned = self
                            .get_default_install_dir("Windows")
                            .to_string_lossy()
                            .to_string();
                    }
                }
            }

            // make sure base directory actually exists (but do not create game dir)
            if !Path::new(&base_path_owned).exists() {
                info!("{:?} does not exist, creating...", base_path_owned);
                std::fs::create_dir_all(&base_path_owned)
                    .map_err(|e| anyhow!("Failed to create base path {}: {}", base_path_owned, e))?;
            }

            install_path = Path::new(&base_path_owned)
                .join(game_folder.trim())
                .to_string_lossy()
                .to_string();
            // normalize (remove . and .. components)
            install_path = normalize_path(&install_path);
        }

        // --- check write access (core.py:1595-1601) ---
        let base_path_check = Path::new(&install_path)
            .parent()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_default();
        if Path::new(&install_path).exists() {
            if !is_writeable(&install_path) {
                bail!("No write access to {:?}", install_path);
            }
        } else if !is_writeable(&base_path_check) {
            bail!("No write access to {:?}", base_path_check);
        }

        info!("Install path: {:?}", install_path);

        // --- repair/resume/force (core.py:1604-1617) ---
        let mut force = force;
        let resume_file: Option<PathBuf>;
        if repair {
            if !repair_use_latest {
                if let Some(ref om) = old_manifest {
                    // use installed manifest for repairs instead of updating
                    new_manifest = om.clone();
                }
            }
            old_manifest = None;

            let filename = clean_filename(&format!("{}.repair", game.app_name));
            resume_file = Some(self.lgd.get_tmp_path().join(filename));
            force = false;
        } else if !force {
            let filename = clean_filename(&format!("{}.resume", game.app_name));
            resume_file = Some(self.lgd.get_tmp_path().join(filename));
        } else {
            resume_file = None;
        }

        // --- select CDN base URL (core.py:1619-1643) ---
        let mut base_url: Option<String> = None;
        if !override_base_url.is_empty() {
            info!("Overriding base URL with {:?}", override_base_url);
            base_url = Some(override_base_url.to_string());
        } else {
            let mut pref_cdn = preferred_cdn.map(|s| s.to_string());
            if pref_cdn.is_none() {
                pref_cdn = self.lgd.config.get("Legendary", "preferred_cdn");
            }
            if let Some(pref) = pref_cdn {
                let mut found = false;
                for url in &base_urls {
                    if url.contains(&pref) {
                        base_url = Some(url.clone());
                        found = true;
                        break;
                    }
                }
                if !found {
                    warn!("Preferred CDN {:?} unavailable, using default selection.", pref);
                }
            }
        }
        // Use first, fail if none known
        if base_url.is_none() {
            if base_urls.is_empty() {
                bail!("No base URLs found, please try again.");
            }
            base_url = Some(base_urls[0].clone());
        }

        let mut base_url = base_url.unwrap();
        if disable_https {
            base_url = base_url.replace("https://", "http://");
        }

        debug!("Using base URL: {:?}", base_url);
        // scheme, cdn_host = base_url.split('/')[0:3:2]
        let parts: Vec<&str> = base_url.split('/').collect();
        let scheme = parts.first().copied().unwrap_or("");
        let cdn_host = parts.get(2).copied().unwrap_or("");
        info!("Selected CDN: {} ({})", cdn_host, scheme.trim_end_matches(':'));

        // --- max_shm / max_workers (core.py:1645-1655) ---
        let mut max_shm = max_shm;
        if max_shm == 0 {
            max_shm = self
                .lgd
                .config
                .get("Legendary", "max_memory")
                .and_then(|v| v.parse::<i64>().ok())
                .unwrap_or(2048);
        }

        let process_opt = if dl_optimizations
            || is_opt_enabled(&game.app_name, &new_manifest.meta.build_version)
        {
            info!("Download order optimizations are enabled.");
            true
        } else {
            false
        };

        let mut max_workers = max_workers;
        if max_workers == 0 {
            max_workers = self
                .lgd
                .config
                .get("Legendary", "max_workers")
                .and_then(|v| v.parse::<usize>().ok())
                .unwrap_or(0);
        }

        // --- create DLManager (core.py:1657-1659) ---
        let mut dlm = DLManager::new(
            PathBuf::from(&install_path),
            base_url,
            manifest_secrets.clone(),
            None, // cache_dir
            status_q,
            max_workers,
            1.0, // update_interval (Python default)
            dl_timeout,
            resume_file,
            max_shm * 1024 * 1024,
            bind_ip.map(|s| s.to_string()),
            platform.starts_with("Win"),
        );

        // --- run analysis (core.py:1660-1665) ---
        let anlres = dlm.run_analysis(
            &new_manifest,
            old_manifest.as_ref(),
            !disable_patching,
            !force,
            file_prefix_filter,
            file_exclude_filter,
            // clone: Python passes the list by reference; the port reuses it below
            file_install_tag.clone(),
            process_opt,
        )?;

        // --- build prereq info (core.py:1667-1670) ---
        let prereq = if !new_manifest.meta.prereq_ids.is_empty() {
            let mut map = Map::new();
            map.insert("ids".to_string(), json!(new_manifest.meta.prereq_ids));
            map.insert("name".to_string(), json!(new_manifest.meta.prereq_name));
            map.insert("path".to_string(), json!(new_manifest.meta.prereq_path));
            map.insert("args".to_string(), json!(new_manifest.meta.prereq_args));
            Some(Value::Object(map))
        } else {
            None
        };

        // --- build uninstaller info (core.py:1672-1675) ---
        let uninstaller = if !new_manifest.meta.uninstall_action_path.is_empty() {
            let mut map = Map::new();
            map.insert("path".to_string(), json!(new_manifest.meta.uninstall_action_path));
            map.insert("args".to_string(), json!(new_manifest.meta.uninstall_action_args));
            Some(Value::Object(map))
        } else {
            None
        };

        // --- offline / OT flags (core.py:1677-1678) ---
        let offline = game
            .metadata
            .get("customAttributes")
            .and_then(|ca| ca.get("CanRunOffline"))
            .and_then(|v| v.get("value"))
            .and_then(Value::as_str)
            .unwrap_or("true");
        let ot = game
            .metadata
            .get("customAttributes")
            .and_then(|ca| ca.get("OwnershipToken"))
            .and_then(|v| v.get("value"))
            .and_then(Value::as_str)
            .unwrap_or("false")
            .to_lowercase();

        let mut file_install_tag = file_install_tag.unwrap_or_default();
        if file_install_tag.is_empty() {
            // Python: if file_install_tag is None: file_install_tag = []
            // (already handled by unwrap_or_default)
        }

        // --- override exe (core.py:1683-1690) ---
        let mut executable = new_manifest.meta.launch_exe.clone();
        if platform != "Mac" {
            if let Some(exe_override) = get_exe_override(&game.app_name) {
                let exe_override_l = exe_override.to_lowercase();
                // make sure that override exe even exists
                if new_manifest
                    .file_manifest_list
                    .elements
                    .iter()
                    .any(|fm| fm.filename.to_lowercase() == exe_override_l)
                {
                    info!(
                        "Launch exe will be changed from {:?} to {:?} for compatibility",
                        executable, exe_override
                    );
                    executable = exe_override;
                }
            }
        }

        // --- resolve egl_guid (core.py:1562-1564) ---
        let mut egl_guid = egl_guid.to_string();
        if let Some(ref ig) = igame {
            if !game.is_dlc() && !ig.egl_guid.is_empty() {
                egl_guid = ig.egl_guid.clone();
            }
        }

        // --- build InstalledGame (core.py:1692-1700) ---
        let igame = InstalledGame {
            app_name: game.app_name.clone(),
            title: game.app_title.clone(),
            version: new_manifest.meta.build_version.clone(),
            prereq_info: prereq,
            manifest_path: override_manifest.to_string(),
            base_urls: base_urls.clone(),
            install_path: install_path.clone(),
            executable,
            launch_parameters: new_manifest.meta.launch_command.clone(),
            can_run_offline: offline == "true",
            requires_ot: ot == "true",
            is_dlc: base_game.is_some(),
            install_size: anlres.install_size,
            egl_guid,
            install_tags: file_install_tag,
            platform: platform.to_string(),
            uninstaller,
            needs_verification: false,
            save_path: None,
            is_preloaded: false,
        };

        Ok((dlm, anlres, igame))
    }

    /// Port of Python check_installation_conditions (core.py:1704-1816, staticmethod).
    ///
    /// Checks various conditions that may prevent a successful installation
    /// (disk space, anticheat, Uplay, EOS, etc.) and returns warnings/failures.
    ///
    /// Deviation: Python uses shutil.disk_usage for free space; the port uses
    /// a platform-specific helper (get_disk_free_space).
    pub fn check_installation_conditions(
        analysis: &AnalysisResult,
        install: &InstalledGame,
        game: &Game,
        updating: bool,
        ignore_space_req: bool,
    ) -> Result<ConditionCheckResult> {
        let mut failures: HashSet<String> = HashSet::new();
        let mut warnings: HashSet<String> = HashSet::new();

        // if on linux, check for eac in the files (core.py:1713-1723)
        if cfg!(not(windows)) {
            if let Some(ref mc) = analysis.manifest_comparison {
                for f in &mc.added {
                    let flower = f.to_lowercase();
                    if flower.contains("easyanticheat") {
                        warnings.insert("(Linux) This game uses EasyAntiCheat and may not run on linux".to_string());
                    } else if flower.contains("beclient") {
                        warnings.insert("(Linux) This game uses BattlEye and may not run on linux".to_string());
                    } else if flower.contains("equ8.dll") {
                        warnings.insert("(Linux) This game is using EQU8 anticheat and may not run on linux".to_string());
                    } else if flower == "fna.dll" || flower == "xna.dll" {
                        warnings.insert("(Linux) This game is using XNA/FNA and may not run in WINE".to_string());
                    }
                }
            }
        }

        // core.py:1725-1728
        if install.requires_ot {
            warnings.insert("This game requires an ownership verification token and likely uses Denuvo DRM.".to_string());
        }
        if !install.can_run_offline {
            warnings.insert("This game is not marked for offline use (may still work).".to_string());
        }

        // core.py:1730-1747: disk space check
        let base_path = Path::new(&install.install_path)
            .parent()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_default();
        if Path::new(&base_path).exists() {
            let min_disk_space = analysis.disk_space_delta;
            match get_disk_free_space(&base_path) {
                Ok(free) => {
                    if free < min_disk_space {
                        let free_gib = free as f64 / (1024.0 * 1024.0 * 1024.0);
                        let required_gib = min_disk_space as f64 / (1024.0 * 1024.0 * 1024.0);
                        if ignore_space_req {
                            warnings.insert(format!(
                                "Potentially not enough available disk space! {:.2} GiB < {:.2} GiB",
                                free_gib, required_gib
                            ));
                        } else {
                            failures.insert(format!(
                                "Not enough available disk space! {:.2} GiB < {:.2} GiB",
                                free_gib, required_gib
                            ));
                        }
                    }
                }
                Err(e) => {
                    warn!("Failed to check disk space for {:?}: {}", base_path, e);
                }
            }
        } else {
            failures.insert(format!(
                "Install path \"{}\" does not exist, make sure all necessary mounts are available. If you previously deleted the game folder without uninstalling, run \"legendary uninstall -y {}\" first.",
                base_path, game.app_name
            ));
        }

        // core.py:1749-1756: check for Uplay-only games
        let mut uplay_required = false;
        let executables: Vec<String> = if let Some(ref mc) = analysis.manifest_comparison {
            mc.added
                .iter()
                .filter(|f| {
                    let lower = f.to_lowercase();
                    lower.ends_with(".exe") && !f.starts_with("Installer/")
                })
                .cloned()
                .collect()
        } else {
            Vec::new()
        };

        if !updating {
            let has_non_uplay = executables.iter().any(|e| !e.to_lowercase().contains("uplay"));
            let has_uplay = executables.iter().any(|e| e.to_lowercase().contains("uplay"));
            if !has_non_uplay && has_uplay {
                uplay_required = true;
                failures.insert("This game requires installation via Uplay and does not ship executable game files.".to_string());
            }
        }

        // core.py:1758-1761: check prereq for Uplay
        if let Some(ref prereq_info) = install.prereq_info {
            if let Some(path) = prereq_info.get("path").and_then(Value::as_str) {
                let prereq_path = path.to_lowercase();
                if prereq_path.contains("uplay") || prereq_path.contains("ubisoft") {
                    uplay_required = true;
                }
            }
        }

        // core.py:1763-1765: check if game launches via Uplay
        if install.executable == "UplayLaunch.exe" {
            uplay_required = true;
        }

        // core.py:1767-1770: check for external account linking
        if let Some(partner_link) = game.partner_link_type() {
            if partner_link != "ubisoft" {
                warnings.insert(format!(
                    "This game requires linking to \"{}\", this is currently unsupported and the game may not work.",
                    partner_link
                ));
            }
        }

        // core.py:1772-1780: Uplay/Ubisoft Connect warning
        let is_ubisoft = game.partner_link_type().as_deref() == Some("ubisoft");
        if uplay_required || is_ubisoft {
            if cfg!(windows) {
                warnings.insert("This game requires installation of Uplay/Ubisoft Connect, direct installation via Uplay is recommended. Use \"legendary activate --uplay\" and follow the instructions.".to_string());
            } else {
                warnings.insert("This game requires installation of Uplay/Ubisoft Connect, direct installation via Uplay running in WINE (e.g. using Lutris) is recommended. Use \"legendary activate --uplay\" and follow the instructions.".to_string());
            }
        }

        // core.py:1782-1799: Detect 2K Launcher
        if install.executable.to_lowercase().contains("2klauncher") {
            warnings.insert("This game uses the 2K Launcher which is does not work with Legendary. Consult the Legendary or EpicLinux Wikis for workarounds (e.g. exe override).".to_string());
            // suggest alternative EXEs
            let mut alts: Vec<String> = Vec::new();
            if let Some(ref mc) = analysis.manifest_comparison {
                let mut all_files: HashSet<String> = HashSet::new();
                all_files.extend(mc.added.iter().cloned());
                all_files.extend(mc.unchanged.iter().cloned());
                all_files.extend(mc.changed.iter().cloned());
                let mut sorted: Vec<String> = all_files.into_iter().collect();
                sorted.sort();
                for fname in sorted {
                    let fname_l = fname.to_lowercase();
                    if fname_l.ends_with(".exe") {
                        if fname_l.contains("prereq") || fname_l.contains("2klauncher") {
                            continue;
                        }
                        alts.push(fname);
                    }
                }
            }
            let alt_str = alts.iter().map(|alt| format!("   + {}", alt)).collect::<Vec<String>>().join("\n");
            warnings.insert(format!(
                "You may want to consider trying one of the following executables (see README for launch parameter/config option usage):\n{}",
                alt_str
            ));
        }

        // core.py:1801-1814: Detect EOS service
        if let Some(ref mc) = analysis.manifest_comparison {
            let eos_installer = mc.added.iter().find(|f| f.to_lowercase().contains("epiconlineservicesinstaller"));
            let has_bootstrapper = mc.added.iter().any(|f| f.to_lowercase().contains("eosbootstrapper"));

            if let Some(installer) = eos_installer {
                warnings.insert(format!(
                    "This game ships the Epic Online Services Windows service, it may have to be installed for the game to work properly. To do so, run \"{}\" inside the game directory after the install has finished.",
                    installer
                ));
            } else if has_bootstrapper {
                warnings.insert("This game ships the Epic Online Services bootstrapper. The Epic Online Services Windows service may have to be installed manually for the game to function properly.".to_string());
            }
        }

        Ok(ConditionCheckResult {
            failures: Some(failures),
            warnings: Some(warnings),
        })
    }

    /// Port of Python get_default_install_dir (core.py:1818-1822).
    ///
    /// Replaces the temporary stub. Returns the configured install directory
    /// for the given platform, with expanduser fallbacks.
    pub fn get_default_install_dir(&self, platform: &str) -> PathBuf {
        if platform == "Mac" {
            let dir = self
                .lgd
                .config
                .get("Legendary", "mac_install_dir")
                .unwrap_or_else(|| "~/Applications".to_string());
            expanduser(&dir)
        } else {
            let dir = self
                .lgd
                .config
                .get("Legendary", "install_dir")
                .unwrap_or_else(|| "~/Games".to_string());
            expanduser(&dir)
        }
    }

    /// Port of Python install_game (core.py:1824-1832).
    ///
    /// Installs a game by saving its metadata and optionally syncing with EGL.
    /// Returns the prereq info dict (empty if no prereqs or already installed).
    ///
    /// egl_export is defined in the section 6 impl block at the file bottom;
    /// its error is propagated, mirroring Python exception propagation.
    pub fn install_game(&mut self, installed_game: &mut InstalledGame) -> Result<Value> {
        if self.egl_sync_enabled() && !installed_game.is_dlc && installed_game.platform.starts_with("Win") {
            if installed_game.egl_guid.is_empty() {
                installed_game.egl_guid = Uuid::new_v4().to_string().replace('-', "").to_uppercase();
            }
            let prereq = self._install_game(installed_game)?;
            self.egl_export(&installed_game.app_name)?;
            return Ok(prereq);
        } else {
            return self._install_game(installed_game);
        }
    }

    /// Port of Python _install_game (core.py:1834-1841).
    ///
    /// Saves game metadata and info to mark it installed. Returns the prereq
    /// info if prereqs are not yet installed, otherwise an empty dict.
    fn _install_game(&mut self, installed_game: &InstalledGame) -> Result<Value> {
        self.lgd.set_installed_game(&installed_game.app_name, installed_game)?;
        if let Some(ref prereq_info) = installed_game.prereq_info {
            let installed = prereq_info
                .get("installed")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if !installed {
                return Ok(prereq_info.clone());
            }
        }
        Ok(Value::Object(Map::new()))
    }

    /// Port of Python uninstall_game (core.py:1843-1864).
    ///
    /// Uninstalls a game, optionally deleting files and the root directory.
    ///
    /// egl_uninstall is defined in the section 6 impl block at the file
    /// bottom (2-arg, matching core.py:2065 — there is no
    /// delete_root_directory parameter there).
    pub fn uninstall_game(
        &mut self,
        installed_game: &InstalledGame,
        delete_files: bool,
        delete_root_directory: bool,
    ) -> Result<()> {
        if !installed_game.egl_guid.is_empty() {
            // Section 6: egl_uninstall (2-arg; core.py:2065 has no
            // delete_root_directory parameter).
            self.egl_uninstall(installed_game, delete_files);
        }

        if delete_files {
            // DO NOT attempt to delete /Applications or ~/Applications on macOS.
            let mut delete_root = delete_root_directory;
            if installed_game.platform == "Mac"
                && installed_game.install_path.ends_with("/Applications")
            {
                delete_root = false;
            }

            let (manifest_bytes, _) = self.get_installed_manifest(&installed_game.app_name)?;
            if let Some(bytes) = manifest_bytes {
                match Self::load_manifest(&bytes) {
                    Ok(manifest) => {
                        let filelist: Vec<String> = manifest
                            .file_manifest_list
                            .elements
                            .iter()
                            .filter(|fm| {
                                fm.install_tags.is_empty()
                                    || fm.install_tags.iter().any(|t| installed_game.install_tags.contains(t))
                            })
                            .map(|fm| fm.filename.clone())
                            .collect();
                        if !delete_filelist(
                            &installed_game.install_path,
                            &filelist,
                            delete_root,
                            true, // silent
                            installed_game.platform.starts_with("Win"),
                        ) {
                            error!(
                                "Deleting {:?} failed, please remove manually.",
                                installed_game.install_path
                            );
                        }
                    }
                    Err(e) => {
                        error!(
                            "Deleting failed with {:?}, please remove {:?} manually.",
                            e, installed_game.install_path
                        );
                    }
                }
            }
        }

        self.lgd.remove_installed_game(&installed_game.app_name)?;
        Ok(())
    }

    /// Port of Python uninstall_tag (core.py:1866-1883).
    ///
    /// Removes files associated with a specific install tag that are no
    /// longer needed by any remaining tag.
    pub fn uninstall_tag(&mut self, installed_game: &InstalledGame) -> Result<()> {
        let (manifest_bytes, _) = self.get_installed_manifest(&installed_game.app_name)?;
        let manifest = manifest_bytes
            .map(|b| Self::load_manifest(&b))
            .transpose()?;
        let Some(manifest) = manifest else {
            return Ok(());
        };

        let mut tags = installed_game.install_tags.clone();
        // Python: if '' not in tags: tags.append('')
        if !tags.iter().any(|t| t.is_empty()) {
            tags.push(String::new());
        }

        // Create list of files that are now no longer needed *and* actually exist on disk
        let filelist: Vec<String> = manifest
            .file_manifest_list
            .elements
            .iter()
            .filter(|fm| {
                // File is no longer needed if none of the tags match
                let still_needed = tags.iter().any(|fit| {
                    if fit.is_empty() {
                        // Empty tag matches files with no install_tags
                        fm.install_tags.is_empty()
                    } else {
                        fm.install_tags.contains(fit)
                    }
                });
                !still_needed
                    && Path::new(&installed_game.install_path)
                        .join(&fm.filename)
                        .exists()
            })
            .map(|fm| fm.filename.clone())
            .collect();

        if !delete_filelist(
            &installed_game.install_path,
            &filelist,
            false, // delete_root_directory
            true,  // silent
            installed_game.platform.starts_with("Win"),
        ) {
            warn!("Deleting some deselected files failed, please check/remove manually.");
        }

        Ok(())
    }
}

// ---- Section 5 private helpers (free functions, S1 convention) -------

/// Normalize a path string (remove . and .. components, collapse separators).
/// Mirrors Python os.path.normpath.
fn normalize_path(path: &str) -> String {
    let p = Path::new(path);
    p.components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<String>>()
        .join(std::path::MAIN_SEPARATOR_STR)
}

/// Check if a path is writable by the current user.
/// Mirrors Python os.access(path, os.W_OK).
fn is_writeable(path: &str) -> bool {
    let p = Path::new(path);
    // If the path exists, check its metadata
    if let Ok(metadata) = std::fs::metadata(p) {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = metadata.permissions().mode();
            return mode & 0o200 != 0; // owner write bit
        }
        #[cfg(windows)]
        {
            // On Windows, try to create a temporary file in the directory
            let parent = p.parent().unwrap_or(p);
            let temp_name = format!(".write_test_{}", std::process::id());
            let temp_path = parent.join(temp_name);
            match std::fs::write(&temp_path, b"") {
                Ok(_) => {
                    let _ = std::fs::remove_file(&temp_path);
                    true
                }
                Err(_) => false,
            }
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = metadata;
            true // assume writable on unknown platforms
        }
    } else {
        // Path doesn't exist; check if parent is writable
        if let Some(parent) = p.parent() {
            return is_writeable(&parent.to_string_lossy());
        }
        false
    }
}

/// Expand a leading ~ to the user's home directory.
/// Mirrors Python os.path.expanduser.
fn expanduser(path: &str) -> PathBuf {
    if path.starts_with("~/") || path == "~" {
        let home = if let Some(home) = std::env::var_os("HOME") {
            PathBuf::from(home)
        } else if let Some(profile) = std::env::var_os("USERPROFILE") {
            PathBuf::from(profile)
        } else {
            PathBuf::new()
        };
        if path == "~" {
            home
        } else {
            home.join(&path[2..])
        }
    } else {
        PathBuf::from(path)
    }
}

/// Get the free disk space in bytes for the filesystem containing path.
/// Mirrors Python shutil.disk_usage(path).free.
#[cfg(unix)]
fn get_disk_free_space(path: &str) -> Result<i64> {
    #[repr(C)]
    struct StatVfs {
        f_bsize: u64,
        f_frsize: u64,
        f_blocks: u64,
        f_bfree: u64,
        f_bavail: u64,
        _rest: [u64; 6],
    }

    unsafe extern "C" {
        fn statvfs(path: *const std::ffi::c_char, buf: *mut StatVfs) -> i32;
    }

    let c_path = std::ffi::CString::new(path)
        .map_err(|e| anyhow!("invalid path: {}", e))?;
    let mut buf = unsafe { std::mem::zeroed::<StatVfs>() };
    let rc = unsafe { statvfs(c_path.as_ptr(), &mut buf) };
    if rc != 0 {
        return Err(anyhow!("statvfs failed for {}", path));
    }
    Ok((buf.f_bavail as i64) * (buf.f_frsize as i64))
}

#[cfg(windows)]
fn get_disk_free_space(path: &str) -> Result<i64> {
    unsafe extern "system" {
        fn GetDiskFreeSpaceExW(
            dir_name: *const u16,
            free_bytes_available: *mut u64,
            total_number_of_bytes: *mut u64,
            total_number_of_free_bytes: *mut u64,
        ) -> i32;
    }

    let wide: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();
    let mut free_avail: u64 = 0;
    let mut total: u64 = 0;
    let mut free_total: u64 = 0;
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            wide.as_ptr(),
            &mut free_avail,
            &mut total,
            &mut free_total,
        )
    };
    if ok == 0 {
        return Err(anyhow!("GetDiskFreeSpaceExW failed for {}", path));
    }
    Ok(free_avail as i64)
}

#[cfg(not(any(unix, windows)))]
fn get_disk_free_space(_path: &str) -> Result<i64> {
    // Fallback: assume 0 (will cause disk space check to fail)
    Ok(0)
}

// ===================================================================
// Section 6 (task-10): core.py:1885-2317 — EGL import/export/sync, EOS
// overlay install management, Crossover bottle flows, and exit().
// Final section of core.rs: all six temporary stubs are replaced by the
// real ports below and the stub block was removed.
// ===================================================================

impl LegendaryCore {
    /// Port of Python prereq_installed (core.py:1885-1888).
    ///
    /// Marks the prereqs of an installed game as installed.
    ///
    /// Deviation: Python raises TypeError when prereq_info is None or not a
    /// dict (item assignment); the port returns Err instead (crate convention).
    pub fn prereq_installed(&mut self, app_name: &str) -> Result<()> {
        let mut igame = self
            .lgd
            .get_installed_game(app_name)
            .ok_or_else(|| anyhow!("Game {} is not installed", app_name))?;
        match igame.prereq_info {
            Some(ref mut value) => {
                if let Some(map) = value.as_object_mut() {
                    map.insert("installed".to_string(), json!(true));
                } else {
                    bail!("prereq_info of {} is not an object", app_name);
                }
            }
            None => bail!("prereq_info of {} is not set", app_name),
        }
        self.lgd.set_installed_game(app_name, &igame)?;
        Ok(())
    }

    /// Port of Python import_game (core.py:1890-1958).
    ///
    /// Imports an externally installed game: loads (or downloads) its
    /// manifest, saves it for the verification step of import, and builds
    /// the InstalledGame metadata. Returns the manifest and the entry.
    ///
    /// Deviations:
    /// - Python takes Game by value and mutates game.base_urls in place;
    ///   the port takes &Game and clones for set_game_meta.
    /// - A mancpn file without an AppName key raises KeyError in Python;
    ///   the port treats it as a non-match.
    /// - Python get_cdn_manifest(game) relies on defaults (platform
    ///   Windows, disable_https false); the Rust client requires them.
    pub fn import_game(
        &mut self,
        game: &Game,
        app_path: &str,
        egl_guid: &str,
        platform: &str,
    ) -> Result<(Manifest, InstalledGame)> {
        let mut needs_verify = true;
        let egstore = Path::new(app_path).join(".egstore");

        // check if the game is from an EGL installation, load manifest if possible
        let mut mf: Option<String> = None;
        let mut manifest_data: Option<Vec<u8>> = None;
        if !game.is_dlc() && egstore.exists() {
            if egl_guid.is_empty() {
                for entry in std::fs::read_dir(&egstore)? {
                    let entry = entry?;
                    let f = entry.file_name().to_string_lossy().to_string();
                    if !f.ends_with(".mancpn") {
                        continue;
                    }

                    debug!("Checking mancpn file {:?}...", f);
                    let mancpn: Value = serde_json::from_slice(&std::fs::read(entry.path())?)?;
                    if mancpn.get("AppName").and_then(Value::as_str) == Some(game.app_name.as_str()) {
                        info!("Found EGL install metadata, verifying...");
                        mf = Some(f.replace(".mancpn", ".manifest"));
                        break;
                    }
                }
            } else {
                mf = Some(format!("{}.manifest", egl_guid));
            }

            if let Some(mf_name) = &mf {
                let mf_path = egstore.join(mf_name);
                if mf_path.exists() {
                    manifest_data = Some(std::fs::read(&mf_path)?);
                } else {
                    warn!(".egstore folder exists but manifest file is missing, continuing as regular import...");
                }
            } else {
                warn!(".egstore folder exists but manifest file is missing, continuing as regular import...");
            }

            // If there's no in-progress installation assume the game doesn't need to be verified
            if mf.is_some() && !egstore.join("bps").exists() {
                needs_verify = false;
                let pending = egstore.join("Pending");
                if pending.exists() {
                    let has_pending = std::fs::read_dir(&pending)
                        .map(|mut entries| entries.next().is_some())
                        .unwrap_or(false);
                    if has_pending {
                        needs_verify = true;
                    }
                }

                if !needs_verify {
                    debug!("No in-progress installation found, assuming complete...");
                }
            }
        }

        let mut manifest_secrets: HashMap<String, String> = HashMap::new();
        let (manifest_data, base_urls) = match manifest_data {
            Some(data) => {
                // base urls being empty isn't an issue, they'll be fetched when updating/repairing
                (data, game.base_urls.clone())
            }
            None => {
                info!("Downloading latest manifest for {:?}...", game.app_name);
                let (data, urls, _, secrets) = self.get_cdn_manifest(game, "Windows", false)?;
                if game.base_urls.is_empty() {
                    let mut game_meta = game.clone();
                    game_meta.base_urls = urls.clone();
                    self.lgd.set_game_meta(&game.app_name, &game_meta)?;
                }
                manifest_secrets = secrets;
                (data, urls)
            }
        };

        // parse and save manifest to disk for verification step of import
        let mut new_manifest = Self::load_manifest(&manifest_data)?;
        new_manifest.decrypt(&manifest_secrets);
        let build_version = new_manifest.meta.build_version.clone();
        self.lgd
            .save_manifest(&game.app_name, &mut new_manifest, &build_version, Some(platform))?;
        let install_size: i64 = new_manifest
            .file_manifest_list
            .elements
            .iter()
            .map(|fm| fm.file_size as i64)
            .sum();

        let prereq = if !new_manifest.meta.prereq_ids.is_empty() {
            let mut map = Map::new();
            map.insert("ids".to_string(), json!(new_manifest.meta.prereq_ids));
            map.insert("name".to_string(), json!(new_manifest.meta.prereq_name));
            map.insert("path".to_string(), json!(new_manifest.meta.prereq_path));
            map.insert("args".to_string(), json!(new_manifest.meta.prereq_args));
            Some(Value::Object(map))
        } else {
            None
        };

        let offline = game
            .metadata
            .get("customAttributes")
            .and_then(|ca| ca.get("CanRunOffline"))
            .and_then(|v| v.get("value"))
            .and_then(Value::as_str)
            .unwrap_or("true");
        let ot = game
            .metadata
            .get("customAttributes")
            .and_then(|ca| ca.get("OwnershipToken"))
            .and_then(|v| v.get("value"))
            .and_then(Value::as_str)
            .unwrap_or("false")
            .to_lowercase();

        let igame = InstalledGame {
            app_name: game.app_name.clone(),
            install_path: app_path.to_string(),
            title: game.app_title.clone(),
            version: build_version,
            base_urls,
            can_run_offline: offline == "true",
            egl_guid: egl_guid.to_string(),
            executable: new_manifest.meta.launch_exe.clone(),
            install_size,
            is_dlc: game.is_dlc(),
            launch_parameters: new_manifest.meta.launch_command.clone(),
            needs_verification: needs_verify,
            platform: platform.to_string(),
            prereq_info: prereq,
            requires_ot: ot == "true",
            // Python dataclass defaults (models/game.py:224-239).
            install_tags: Vec::new(),
            manifest_path: String::new(),
            uninstaller: None,
            save_path: None,
            is_preloaded: false,
        };

        Ok((new_manifest, igame))
    }

    /// Port of Python egl_get_importable (core.py:1960-1964).
    ///
    /// EGL manifests that are not installed, are main games (not DLC),
    /// and are owned (present in the asset database).
    ///
    /// Deviation: Python propagates exceptions from get_manifests; the
    /// port returns Err (crate convention).
    pub fn egl_get_importable(&mut self) -> Result<Vec<EGLManifest>> {
        let mut result = Vec::new();
        for g in self.egl.get_manifests()? {
            if !self.is_installed(&g.app_name)
                && g.main_game_appname == g.app_name
                && self.asset_valid(&g.app_name)
            {
                result.push(g);
            }
        }
        Ok(result)
    }

    /// Port of Python egl_get_exportable (core.py:1966-1970).
    ///
    /// Installed Windows games without an EGL manifest (export candidates).
    ///
    /// Deviation: Python propagates exceptions from read_manifests; the
    /// port returns Err. get_installed_list runs the EGL sync but cannot
    /// fail in its Rust signature (see get_installed_list).
    pub fn egl_get_exportable(&mut self) -> Result<Vec<InstalledGame>> {
        if self.egl.manifests.is_empty() {
            self.egl.read_manifests()?;
        }
        let mut result = Vec::new();
        for g in self.get_installed_list(false) {
            if !self.egl.manifests.contains_key(&g.app_name) && g.platform.starts_with("Win") {
                result.push(g);
            }
        }
        Ok(result)
    }

    /// Port of Python egl_import (core.py:1972-2024).
    ///
    /// Imports a game already installed by the Epic Games Launcher: copies
    /// its .egstore manifest into Legendary state and marks it installed.
    ///
    /// Deviations:
    /// - Python raises ValueError when the game is not in the asset
    ///   database; the port returns Err (crate convention).
    /// - Python catches only ValueError from get_manifest; anyhow errors
    ///   cannot be distinguished by type, so any error takes the
    ///   ValueError path (fatal log, import skipped).
    /// - Python raises AttributeError when programdata_path is unset;
    ///   the port returns Err.
    pub fn egl_import(&mut self, app_name: &str) -> Result<()> {
        if !self.asset_valid(app_name) {
            bail!("To-be-imported game {} not in game asset database!", app_name);
        }
        if !self.lgd.lock_installed() {
            warn!("Could not acquire lock for EGL import");
            return Ok(());
        }

        debug!("Importing {:?} from EGL", app_name);
        // load egl json file
        let egl_game = match self.egl.get_manifest(app_name) {
            Ok(manifest) => manifest,
            Err(_) => {
                error!("EGL Manifest for {} could not be loaded, not importing!", app_name);
                return Ok(());
            }
        };
        // convert egl json file
        let mut lgd_igame = egl_game.to_lgd_igame();

        // fix path on Linux if the game is installed to a Windows drive mapping
        if !cfg!(windows) && !lgd_igame.install_path.starts_with('/') {
            let drive_letter = lgd_igame
                .install_path
                .chars()
                .take(2)
                .collect::<String>()
                .to_lowercase();
            let programdata = self
                .egl
                .programdata_path
                .as_ref()
                .ok_or_else(|| anyhow!("EGS ProgramData path is not set"))?;
            let programdata_str = programdata.to_string_lossy().into_owned();
            // Python str.partition: the part before the first ProgramData,
            // or the whole string when the separator is absent.
            let drive_c_path: &str = match programdata_str.split_once("ProgramData") {
                Some((head, _)) => head,
                None => programdata_str.as_str(),
            };
            let wine_pfx = realpath(&Path::new(drive_c_path).join("..").to_string_lossy());
            let mapped_path = realpath(
                &Path::new(&wine_pfx)
                    .join("dosdevices")
                    .join(&drive_letter)
                    .to_string_lossy(),
            );

            if mapped_path.contains("dosdevices") {
                error!(
                    "Unable to resolve path for mapped drive {:?} for WINE prefix at {:?}",
                    drive_letter, wine_pfx
                );
                return Ok(());
            }

            let game_path = lgd_igame
                .install_path
                .get(2..)
                .unwrap_or("")
                .replace('\\', "/");
            let game_path = game_path.trim_start_matches('/');
            let new_path = realpath(&Path::new(&mapped_path).join(game_path).to_string_lossy());
            info!(
                "Adjusted game install path from {:?} to {:?}",
                lgd_igame.install_path, new_path
            );
            lgd_igame.install_path = new_path;
        }

        // check if manifest exists
        let manifest_filename = Path::new(&lgd_igame.install_path)
            .join(".egstore")
            .join(format!("{}.manifest", lgd_igame.egl_guid));
        if !manifest_filename.exists() {
            warn!("Game Manifest {:?} not found, cannot import!", manifest_filename);
            return Ok(());
        }

        // load manifest file and copy it over
        let manifest_data = std::fs::read(&manifest_filename)?;
        let mut new_manifest = Self::load_manifest(&manifest_data)?;
        let build_version = new_manifest.meta.build_version.clone();
        self.lgd.save_manifest(
            &lgd_igame.app_name,
            &mut new_manifest,
            &build_version,
            Some("Windows"),
        )?;

        // transfer install tag choices to config
        if !lgd_igame.install_tags.is_empty() {
            let tags = lgd_igame.install_tags.join(",");
            self.lgd.config.set(app_name, "install_tags", Some(&tags));
        }

        // mark game as installed
        let _ = self._install_game(&lgd_igame)?;
        Ok(())
    }

    /// Port of Python egl_export (core.py:2026-2063).
    ///
    /// Exports an installed game to the Epic Games Launcher: writes the
    /// manifest and a mancpn file into the game .egstore folder and saves
    /// the EGL manifest.
    ///
    /// Deviations:
    /// - Python raises AttributeError when the game meta or installed-game
    ///   entry is missing; the port returns Err (crate convention).
    /// - Python json.dump uses indent=4 and sort_keys=True; serde_json
    ///   to_string_pretty uses a 2-space indent, but the default
    ///   (BTreeMap) Map serializes keys in sorted order.
    pub fn egl_export(&mut self, app_name: &str) -> Result<()> {
        if !self.lgd.lock_installed() {
            warn!("Could not acquire lock for EGL import");
            return Ok(());
        }

        debug!("Exporting {:?} to EGL", app_name);
        // load igame/game
        let lgd_game = self
            .get_game(app_name, false, None)?
            .ok_or_else(|| anyhow!("Game unknown!"))?;
        let mut lgd_igame = self
            ._get_installed_game(app_name)
            .ok_or_else(|| anyhow!("Game {} is not installed", app_name))?;
        let (manifest_data, _) = self.get_installed_manifest(app_name)?;
        let manifest_data = match manifest_data {
            Some(data) => data,
            None => {
                error!("Game Manifest for {:?} not found, cannot export!", app_name);
                return Ok(());
            }
        };

        // create guid if it's not set already
        if lgd_igame.egl_guid.is_empty() {
            lgd_igame.egl_guid = Uuid::new_v4().to_string().replace('-', "").to_uppercase();
            let _ = self._install_game(&lgd_igame)?;
        }
        // convert to egl manifest
        let egl_game = EGLManifest::from_lgd_game(&lgd_game, &lgd_igame);

        // make sure .egstore folder exists
        let egstore_folder = Path::new(&lgd_igame.install_path).join(".egstore");
        if !egstore_folder.exists() {
            std::fs::create_dir_all(&egstore_folder)?;
        }

        // copy manifest and create mancpn file in .egstore folder
        let manifest_path = egstore_folder.join(format!("{}.manifest", egl_game.installation_guid));
        std::fs::write(&manifest_path, &manifest_data)
            .map_err(|e| anyhow!("failed to write {}: {}", manifest_path.display(), e))?;

        let mancpn = json!({
            "FormatVersion": 0,
            "AppName": app_name,
            "CatalogItemId": lgd_game.catalog_item_id(),
            "CatalogNamespace": lgd_game.namespace(),
        });
        let mancpn_path = egstore_folder.join(format!("{}.mancpn", egl_game.installation_guid));
        let mancpn_text = serde_json::to_string_pretty(&mancpn)?;
        std::fs::write(&mancpn_path, mancpn_text)
            .map_err(|e| anyhow!("failed to write {}: {}", mancpn_path.display(), e))?;

        // And finally, write the file for EGL
        self.egl.set_manifest(&egl_game)?;
        Ok(())
    }

    /// Port of Python egl_uninstall (core.py:2065-2075).
    ///
    /// Deletes the EGL manifest for a game and optionally its .egstore
    /// folder.
    ///
    /// Deviations:
    /// - The handoff mentioned a third Python parameter
    ///   delete_root_directory=True, but core.py:2065 defines
    ///   egl_uninstall(self, igame, delete_files=True) with only two
    ///   parameters, so the S5 uninstall_game call site is unchanged.
    /// - Python distinguishes ValueError and FileNotFoundError from
    ///   delete_manifest with different warnings; anyhow errors cannot
    ///   be distinguished by type, so every error logs one warning.
    /// - Returns () because Python never raises here: delete_manifest
    ///   errors are caught and delete_folder only returns a bool.
    pub fn egl_uninstall(&mut self, igame: &InstalledGame, delete_files: bool) {
        if let Err(e) = self.egl.delete_manifest(&igame.app_name) {
            warn!("Deleting EGL manifest failed: {:?}", e);
        }

        if delete_files {
            let egstore = Path::new(&igame.install_path).join(".egstore");
            delete_folder(&egstore.to_string_lossy(), true);
        }
    }

    /// Port of Python egl_restore_or_uninstall (core.py:2077-2086).
    ///
    /// Checks if the game binary is still present; if not, uninstalls,
    /// otherwise re-exports the game to EGL.
    pub fn egl_restore_or_uninstall(&mut self, igame: &mut InstalledGame) -> Result<()> {
        // check if game binary is still present, if not; uninstall
        let exe_path = Path::new(&igame.install_path).join(igame.executable.trim_start_matches('/'));
        if !exe_path.exists() {
            warn!("Synced game's files no longer exists, assuming it has been uninstalled.");
            igame.egl_guid = String::new();
            // Python defaults: delete_files=False, delete_root_directory=False.
            self.uninstall_game(igame, false, false)
        } else {
            info!("Game files exist, assuming game is still installed, re-exporting to EGL...");
            self.egl_export(&igame.app_name)
        }
    }

    /// Port of Python egl_sync (core.py:2088-2136).
    ///
    /// Syncs game installs between Legendary and the Epic Games Launcher.
    ///
    /// Deviations:
    /// - Python app_name='' default maps to None (full sync); a Some("")
    ///   argument is also treated as a full sync, mirroring Python
    ///   falsiness.
    /// - Python propagates exceptions from egl_import,
    ///   egl_restore_or_uninstall, and get_manifest; the port returns
    ///   Err (crate convention).
    pub fn egl_sync(&mut self, app_name: Option<&str>) -> Result<()> {
        if !self.lgd.lock_installed() {
            warn!("Could not acquire lock for EGL sync");
            return Ok(());
        }

        // read egl json files
        match app_name.filter(|name| !name.is_empty()) {
            Some(app_name) => {
                let lgd_igame = self
                    ._get_installed_game(app_name)
                    .ok_or_else(|| anyhow!("Game {} is not installed", app_name))?;
                if self.egl.manifests.is_empty() {
                    self.egl.read_manifests()?;
                }

                if !self.egl.manifests.contains_key(app_name) {
                    info!(
                        "Synced app {:?} is no longer in the EGL manifest list.",
                        app_name
                    );
                    let mut igame = lgd_igame;
                    return self.egl_restore_or_uninstall(&mut igame);
                } else {
                    let egl_igame = self.egl.get_manifest(app_name)?;
                    if egl_igame.app_version_string.as_deref() != Some(lgd_igame.version.as_str())
                        || egl_igame.install_tags != lgd_igame.install_tags
                    {
                        info!(
                            "App {:?} has been updated from EGL, syncing...",
                            egl_igame.app_name
                        );
                        return self.egl_import(&egl_igame.app_name);
                    }
                }
            }
            None => {
                // check EGL -> Legendary sync
                for egl_igame in self.egl.get_manifests()? {
                    if egl_igame.main_game_appname != egl_igame.app_name {
                        // skip DLC
                        continue;
                    }
                    if !self.asset_valid(&egl_igame.app_name) {
                        // skip non-owned games
                        continue;
                    }

                    if !self._is_installed(&egl_igame.app_name) {
                        self.egl_import(&egl_igame.app_name)?;
                    } else {
                        let lgd_igame = self
                            ._get_installed_game(&egl_igame.app_name)
                            .ok_or_else(|| anyhow!("Game {} is not installed", egl_igame.app_name))?;
                        if egl_igame.app_version_string.as_deref()
                            != Some(lgd_igame.version.as_str())
                            || egl_igame.install_tags != lgd_igame.install_tags
                        {
                            info!(
                                "App {:?} has been updated from EGL, syncing...",
                                egl_igame.app_name
                            );
                            self.egl_import(&egl_igame.app_name)?;
                        }
                    }
                }

                // Check for games that have been uninstalled
                for mut lgd_igame in self._get_installed_list(false) {
                    if lgd_igame.egl_guid.is_empty() {
                        // skip non-exported
                        continue;
                    }
                    if self.egl.manifests.contains_key(&lgd_igame.app_name) {
                        continue;
                    }

                    info!(
                        "Synced app {:?} is no longer in the EGL manifest list.",
                        lgd_igame.app_name
                    );
                    self.egl_restore_or_uninstall(&mut lgd_igame)?;
                }
            }
        }

        Ok(())
    }

    /// Port of Python egl_sync_enabled (core.py:2138-2140, property).
    ///
    /// Deviation: the Python property becomes a method (crate convention);
    /// configparser getboolean is mirrored with the config_getbool helper
    /// (unparseable values are false instead of raising).
    pub fn egl_sync_enabled(&self) -> bool {
        config_getbool(&self.lgd.config, "Legendary", "egl_sync", false)
    }

    /// Port of Python check_for_overlay_updates (core.py:2142-2157).
    ///
    /// Refreshes the cached overlay version when missing or older than 24
    /// hours, then compares it with the installed overlay version.
    ///
    /// Deviations:
    /// - Python raises AttributeError when no overlay install info exists
    ///   (installed.version on None); the port returns Err.
    /// - Python raises KeyError on missing data/last_update/buildVersion
    ///   keys; the port treats missing data/last_update as missing/stale
    ///   and returns Err for a missing buildVersion.
    /// - Python relies on get_game_manifest defaults (platform Windows,
    ///   label Live); the Rust client requires them explicitly.
    pub fn check_for_overlay_updates(&mut self) -> Result<()> {
        let now = chrono::Utc::now().timestamp() as f64;
        let (mut version_info, needs_refresh) = {
            let cached = self.lgd.get_cached_overlay_version();
            let data = cached.get("data").cloned();
            let last_update = cached
                .get("last_update")
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            // Python truthiness: None/null data counts as missing.
            let missing = data.as_ref().map_or(true, |value| value.is_null());
            let stale = (now - last_update) > 24.0 * 3600.0;
            (data, missing || stale)
        };

        if needs_refresh {
            // start anonymous session for update check if we're not logged in yet
            if !self.logged_in {
                self.egs.start_session(None, None, None, true)?;
            }

            let overlay = eos_overlay_app();
            let namespace = overlay
                .namespace()
                .ok_or_else(|| anyhow!("EOSOverlayApp has no namespace"))?;
            let catalog_item_id = overlay
                .catalog_item_id()
                .ok_or_else(|| anyhow!("EOSOverlayApp has no catalog item id"))?;
            let manifest_response = self.egs.get_game_manifest(
                &namespace,
                &catalog_item_id,
                &overlay.app_name,
                "Windows",
                "Live",
            )?;
            let vi = manifest_response
                .get("elements")
                .and_then(Value::as_array)
                .and_then(|elements| elements.first())
                .cloned()
                .ok_or_else(|| anyhow!("Overlay manifest response has no elements"))?;
            self.lgd.set_cached_overlay_version(vi.clone())?;
            version_info = Some(vi);
        }

        let version_info =
            version_info.ok_or_else(|| anyhow!("Overlay version info is missing"))?;
        let installed_version = self
            .lgd
            .get_overlay_install_info()
            .map(|igame| igame.version.clone())
            .ok_or_else(|| anyhow!("Overlay install info is missing"))?;
        let build_version = version_info
            .get("buildVersion")
            .ok_or_else(|| anyhow!("Overlay version info has no buildVersion"))?;
        self.overlay_update_available = *build_version != json!(installed_version);
        Ok(())
    }

    /// Port of Python is_overlay_installed (core.py:2159-2160).
    ///
    /// Deviation: the stub was &self, but LGDLFS::get_overlay_install_info
    /// needs &mut self (it caches the parsed file), so the method takes
    /// &mut self; the S1 _login call site is unaffected.
    pub fn is_overlay_installed(&mut self) -> bool {
        self.lgd.get_overlay_install_info().is_some()
    }

    /// Port of Python is_overlay_install (core.py:2162-2164, staticmethod).
    pub fn is_overlay_install(path: &str) -> bool {
        Path::new(path).join("EOSOVH-Win64-Shipping.dll").exists()
    }

    /// Port of Python search_overlay_installs (core.py:2166-2200).
    ///
    /// Finds EOS overlay installs: the recorded install path, the launcher
    /// and EOSH default locations, and the registry overlay path.
    ///
    /// Deviations:
    /// - Python raises TypeError when prefix is None on non-Windows; the
    ///   port uses an empty prefix (relative paths, which will not match).
    /// - The Rust query_registry_entries (task-7) returns overlay_path as
    ///   a Vec<String> where Python has a scalar; the first entry is used.
    /// - Python os.path.expandvars keeps %programfiles(x86)% literal when
    ///   unset; the port keeps the literal as well.
    pub fn search_overlay_installs(&mut self, prefix: Option<&str>) -> Vec<String> {
        let mut locations: Vec<String> = Vec::new();
        if let Some(install_info) = self.lgd.get_overlay_install_info() {
            locations.push(install_info.install_path.clone());
        }

        let overlay = eos_overlay_app();
        if cfg!(windows) {
            // Launcher path
            let program_files =
                std::env::var("PROGRAMFILES(X86)").unwrap_or_else(|_| "%programfiles(x86)%".to_string());
            locations.push(format!(
                "{}\\Epic Games\\Launcher\\Portal\\Extras\\Overlay",
                program_files
            ));
            // EOSH path
            locations.push(format!(
                "{}\\Epic Games\\Epic Online Services\\managedArtifacts\\{}",
                program_files, overlay.app_name
            ));
        } else {
            let prefix = prefix.unwrap_or("");
            // Launcher path
            locations.push(
                Path::new(prefix)
                    .join("drive_c")
                    .join("Program Files (x86)")
                    .join("Epic Games/Launcher/Portal/Extras/Overlay")
                    .to_string_lossy()
                    .into_owned(),
            );
            // EOSH path
            locations.push(
                Path::new(prefix)
                    .join("drive_c")
                    .join("Program Files (x86)")
                    .join(format!(
                        "Epic Games/Epic Online Services/managedArtifacts/{}",
                        overlay.app_name
                    ))
                    .to_string_lossy()
                    .into_owned(),
            );
        }

        // normalise all paths
        let mut locations: Vec<String> = locations
            .iter()
            .map(|location| normalize_path(location))
            .collect();

        let paths = query_registry_entries(prefix);
        if let Some(reg_path) = paths
            .get("overlay_path")
            .and_then(|paths| paths.first())
            .filter(|path| !path.is_empty())
        {
            let normalized = normalize_path(reg_path);
            if !locations.contains(&normalized) {
                locations.push(reg_path.clone());
            }
        }

        let mut found = Vec::new();
        for location in &locations {
            if Self::is_overlay_install(location) {
                found.push(location.clone());
            }
        }

        found
    }

    /// Port of Python prepare_overlay_install (core.py:2202-2236).
    ///
    /// Prepares an overlay install: downloads and analyses the overlay
    /// manifest, checks disk space, and builds the InstalledGame metadata.
    /// Returns the DLManager, the analysis result, and the igame.
    ///
    /// Deviations:
    /// - Python raises ValueError when disk space is insufficient; the
    ///   port returns Err (crate convention).
    /// - Python get_cdn_manifest(EOSOverlayApp) relies on defaults
    ///   (platform Windows, disable_https false); the Rust client
    ///   requires them explicitly.
    /// - Python min(0, install_size - current_size) always yields a
    ///   non-positive value (an apparent bug); kept as-is, Python is spec.
    pub fn prepare_overlay_install(
        &mut self,
        path: Option<&str>,
    ) -> Result<(DLManager, AnalysisResult, InstalledGame)> {
        // start anonymous session for update check if we're not logged in yet
        if !self.logged_in {
            self.egs.start_session(None, None, None, true)?;
        }

        let overlay = eos_overlay_app();
        let (manifest_data, base_urls, _, manifest_secrets) =
            self.get_cdn_manifest(&overlay, "Windows", false)?;
        let manifest = Self::load_manifest(&manifest_data)?;

        let existing_install = self
            .lgd
            .get_overlay_install_info()
            .map(|igame| igame.install_path.clone());
        let path = match existing_install {
            Some(path) => path,
            None => match path {
                Some(path) => path.to_string(),
                None => self
                    .get_default_install_dir("Windows")
                    .join(".overlay")
                    .to_string_lossy()
                    .into_owned(),
            },
        };

        let mut dlm = DLManager::new(
            PathBuf::from(&path),
            base_urls
                .first()
                .cloned()
                .ok_or_else(|| anyhow!("No base URLs returned by API"))?,
            manifest_secrets,
            None, // cache_dir
            None, // status_q
            0,    // max_workers (auto)
            1.0,  // update_interval (Python default)
            10.0, // dl_timeout (Python default)
            None, // resume_file
            1024 * 1024 * 1024, // max_shared_memory (Python default 1 GiB)
            None, // bind_ip
            true, // case_insensitive (Python default)
        );

        let analysis_result =
            dlm.run_analysis(&manifest, None, true, true, None, None, None, false)?;

        let mut install_size = analysis_result.install_size;
        if Path::new(&path).exists() {
            let current_size = get_dir_size(&path) as i64;
            install_size = std::cmp::min(0, install_size - current_size);
        }

        let mut parent_dir = PathBuf::from(&path);
        while !parent_dir.exists() {
            match parent_dir.parent() {
                Some(parent) => parent_dir = parent.to_path_buf(),
                // Python os.path.split on the root returns the root itself;
                // std Path::parent returns None, and the root always exists.
                None => break,
            }
        }

        let free = get_disk_free_space(&parent_dir.to_string_lossy())?;
        if free < install_size {
            bail!(
                "Not enough space to install overlay: {:.2} MiB < {:.2} MiB",
                free as f64 / 1024.0 / 1024.0,
                install_size as f64 / 1024.0 / 1024.0
            );
        }

        let igame = InstalledGame {
            app_name: overlay.app_name.clone(),
            install_path: path,
            title: overlay.app_title.clone(),
            version: manifest.meta.build_version.clone(),
            base_urls,
            install_size: analysis_result.install_size,
            // Python dataclass defaults (models/game.py:224-239).
            can_run_offline: false,
            egl_guid: String::new(),
            executable: String::new(),
            install_tags: Vec::new(),
            is_dlc: false,
            launch_parameters: String::new(),
            manifest_path: String::new(),
            needs_verification: false,
            platform: "Windows".to_string(),
            prereq_info: None,
            uninstaller: None,
            requires_ot: false,
            save_path: None,
            is_preloaded: false,
        };

        Ok((dlm, analysis_result, igame))
    }

    /// Port of Python finish_overlay_install (core.py:2238-2239).
    pub fn finish_overlay_install(&mut self, igame: InstalledGame) -> Result<()> {
        self.lgd.set_overlay_install_info(igame)?;
        Ok(())
    }

    /// Port of Python remove_overlay_install (core.py:2241-2245).
    ///
    /// Deviation: Python raises AttributeError when no overlay install info
    /// exists; the port returns Err.
    pub fn remove_overlay_install(&mut self) -> Result<()> {
        let install_path = self
            .lgd
            .get_overlay_install_info()
            .map(|igame| igame.install_path.clone())
            .ok_or_else(|| anyhow!("Overlay install info is missing"))?;
        if Path::new(&install_path).exists() {
            delete_folder(&install_path, true);
        }
        self.lgd.remove_overlay_install_info()?;
        Ok(())
    }

    /// Port of Python get_available_bottles (core.py:2247-2250).
    ///
    /// Deviation: Python raises TypeError when the cached data is null
    /// (None.get on cx_bottles); the port returns an empty list instead.
    pub fn get_available_bottles(&mut self) -> Result<Vec<Value>> {
        self.check_for_updates(true)?;
        let cached = self.lgd.get_cached_version();
        let bottles = cached
            .get("data")
            .and_then(|data| data.get("cx_bottles"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        Ok(bottles)
    }

    /// Port of Python prepare_bottle_download (core.py:2252-2278).
    ///
    /// Downloads and analyses a Crossover bottle manifest; returns the
    /// DLManager, the analysis result, and the bottle path.
    ///
    /// Deviations:
    /// - Python raise_for_status raises for 4xx/5xx; the port returns
    ///   Err.
    /// - Python raises FileExistsError/ValueError; the port returns Err.
    pub fn prepare_bottle_download(
        &mut self,
        bottle_name: &str,
        manifest_url: &str,
        base_url: Option<&str>,
    ) -> Result<(DLManager, AnalysisResult, String)> {
        let (status, content) = self.egs.unauth_get(manifest_url)?;
        if status >= 400 {
            bail!("Failed to download bottle manifest: HTTP status {}", status);
        }
        let manifest = Self::load_manifest(&content)?;

        let base_url = match base_url {
            Some(url) if !url.is_empty() => url.to_string(),
            _ => manifest_url
                .rsplit_once('/')
                .map(|(head, _)| head.to_string())
                .unwrap_or_default(),
        };

        let path = mac_get_bottle_path(bottle_name);
        if Path::new(&path).exists() {
            bail!("Bottle {} already exists", bottle_name);
        }

        let mut dlm = DLManager::new(
            PathBuf::from(&path),
            base_url,
            HashMap::new(),
            None, // cache_dir
            None, // status_q
            0,    // max_workers (auto)
            1.0,  // update_interval (Python default)
            10.0, // dl_timeout (Python default)
            None, // resume_file
            1024 * 1024 * 1024, // max_shared_memory (Python default 1 GiB)
            None, // bind_ip
            true, // case_insensitive (Python default)
        );

        let analysis_result =
            dlm.run_analysis(&manifest, None, true, true, None, None, None, false)?;

        let install_size = analysis_result.install_size;

        let mut parent_dir = PathBuf::from(&path);
        while !parent_dir.exists() {
            match parent_dir.parent() {
                Some(parent) => parent_dir = parent.to_path_buf(),
                None => break,
            }
        }

        let free = get_disk_free_space(&parent_dir.to_string_lossy())?;
        if free < install_size {
            bail!(
                "Not enough space to setup bottle: {:.2} MiB < {:.2} MiB",
                free as f64 / 1024.0 / 1024.0,
                install_size as f64 / 1024.0 / 1024.0
            );
        }

        Ok((dlm, analysis_result, path))
    }

    /// Port of Python finish_bottle_setup (core.py:2280-2306).
    ///
    /// Creates the standard symlinks inside a newly downloaded Crossover
    /// bottle.
    ///
    /// Deviations:
    /// - Python makedirs errors propagate but symlink errors are logged;
    ///   the port matches (create_dir_all propagates, symlink failure
    ///   warns).
    /// - os.symlink on Windows picks a directory symlink when the target
    ///   is a directory (CPython behaviour); see the create_symlink
    ///   helper.
    pub fn finish_bottle_setup(&mut self, bottle_name: &str) -> Result<()> {
        let path = mac_get_bottle_path(bottle_name);

        info!("Creating bottle symlinks...");
        let home = expanduser("~");
        let symlinks: Vec<(String, String)> = vec![
            ("dosdevices/c:".to_string(), "../drive_c".to_string()),
            ("dosdevices/y:".to_string(), home.to_string_lossy().into_owned()),
            ("dosdevices/z:".to_string(), "/".to_string()),
            (
                "drive_c/users/crossover/Desktop/My Mac Desktop".to_string(),
                expanduser("~/Desktop").to_string_lossy().into_owned(),
            ),
            (
                "drive_c/users/crossover/Downloads".to_string(),
                expanduser("~/Downloads").to_string_lossy().into_owned(),
            ),
            (
                "drive_c/users/crossover/My Documents".to_string(),
                expanduser("~/Documents").to_string_lossy().into_owned(),
            ),
            (
                "drive_c/users/crossover/My Music".to_string(),
                expanduser("~/Music").to_string_lossy().into_owned(),
            ),
            (
                "drive_c/users/crossover/My Pictures".to_string(),
                expanduser("~/Pictures").to_string_lossy().into_owned(),
            ),
            (
                "drive_c/users/crossover/My Videos".to_string(),
                expanduser("~/Movies").to_string_lossy().into_owned(),
            ),
            (
                "drive_c/users/crossover/Templates".to_string(),
                Path::new(&path)
                    .join("dosdevices/c:/users/crossover/My Documents")
                    .to_string_lossy()
                    .into_owned(),
            ),
        ];

        for (link, target) in &symlinks {
            let link_path = Path::new(&path).join(link);
            if let Some(parent) = link_path.parent() {
                if !parent.exists() {
                    std::fs::create_dir_all(parent)?;
                }
            }

            if let Err(e) = create_symlink(target, &link_path) {
                error!(
                    "Failed to create symlink {} -> {}: {:?}",
                    link_path.display(),
                    target,
                    e
                );
            }
        }

        Ok(())
    }

    /// Port of Python remove_bottle (core.py:2308-2312, staticmethod).
    pub fn remove_bottle(bottle_name: &str) {
        let path = mac_get_bottle_path(bottle_name);
        if Path::new(&path).exists() {
            delete_folder(&path, true);
        }
    }

    /// Port of Python exit (core.py:2314-2318).
    ///
    /// Do cleanup, config saving, and exit. Python save_config may raise;
    /// the port returns Err (crate convention).
    pub fn exit(&mut self) -> Result<()> {
        self.lgd.save_config()?;
        Ok(())
    }
}

// ---- Section 6 private helpers (free functions, S1 convention) -------

/// Port of Python os.path.realpath: resolve to an absolute path, following
/// symlinks.
///
/// std::fs::canonicalize fails on non-existent paths but Python realpath
/// never fails, so the input is returned unchanged on error; the Windows
/// verbatim prefix that canonicalize adds is stripped (same convention as
/// the cloud-saves section).
fn realpath(path: &str) -> String {
    match std::fs::canonicalize(path) {
        Ok(canonical) => strip_verbatim_prefix(&canonical.to_string_lossy()),
        Err(_) => path.to_string(),
    }
}

/// Create a symlink, mirroring Python os.symlink.
///
/// On Windows, CPython picks a directory symlink when the target is a
/// directory; the port matches (the downloader workers use symlink_file
/// for file targets only).
fn create_symlink(target: &str, link: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, link)
    }
    #[cfg(windows)]
    {
        if Path::new(target).is_dir() {
            std::os::windows::fs::symlink_dir(target, link)
        } else {
            std::os::windows::fs::symlink_file(target, link)
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (target, link);
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "symlinks are not supported on this platform",
        ))
    }
}

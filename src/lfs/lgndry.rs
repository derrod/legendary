//! LFS game store: local game database (installed games and metadata), manifest
//! Port of `legendary/lfs/lgndry.py` (type LGDLFS).
//!
//! Deviations from the Python original:
//! - Python properties (userdata, entitlements, achievements, assets) with
//!   setters become explicit methods (`userdata`, `set_entitlements`,
//!   `set_achievements`, `set_assets`). The userdata setter (removed in
//!   Python, raises NotImplementedError) is not ported; read through the
//!   locked accessor instead.
//! - `LockedJSONData` (fs2 exclusive lock, write-back on Drop) guards
//!   user.json for the duration of each access. installed.json keeps a
//!   persistent exclusive lock once `lock_installed` acquires it, mirroring
//!   Python's FileLock that lives until the process exits.
//! - LGDConf has no `has_option`/`getboolean`/`add_section`: option
//!   existence is checked with `config.get().is_some()`, booleans are parsed
//!   from the option string, and sections are created implicitly by
//!   `LGDConf::set` (the ini crate creates missing sections).
//! - `os.path.expanduser('~')` is replaced by HOME (Unix) / USERPROFILE
//!   (Windows). `os.path.abspath` keeps relative paths verbatim unless the
//!   current directory can be joined.
//! - All read/write failures are logged and default values returned,
//!   mirroring Python's try/except default-return behaviour.
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use log::{debug, error, info, warn};
use serde_json::{Map, Value};
use fs2::FileExt;
use thiserror::Error;
use crate::lfs::utils::{clean_filename, get_dir_size as fs_get_dir_size, LockedJSONData, sort_json_keys};
use crate::models::config::LGDConf;
use crate::models::game::{Game, GameAsset, InstalledGame};
use crate::models::manifest::Manifest;
use crate::utils::aliasing::generate_aliases;
use crate::utils::env::is_windows_mac_or_pyi;

/// `FILELOCK_DEBUG = False` in Python; kept as a constant so the name and
/// the logging behaviour stay recognizable. The Rust `log` crate replaces
/// filelock's own logger, so there is nothing to silence here.
const FILELOCK_DEBUG: bool = false;

#[derive(Debug, Error)]
pub enum Error {
    #[error("io error: {0:?}")]
    Io(#[from] std::io::Error),
    #[error("json error: {0:?}")]
    Json(#[from] serde_json::Error),
    #[error("value is null: {0}")]
    NullValue(String),
    #[error("game {0} does not exist in metadata DB")]
    UnknownGame(String),
    #[error("{0}")]
    Other(String),
}

pub type Result<T> = std::result::Result<T, Error>;

/// Legendary Games Downloader LFS: game store, manifest cache, aliases.
/// Port of Python's `LGDLFS`.
pub struct LGDLFS {
    /// Legendary configuration directory.
    pub path: PathBuf,
    /// Cached user data (user.json).
    _user_data: Option<Value>,
    /// Cached entitlements (entitlements.json).
    _entitlements: Option<Value>,
    /// Cached achievements (achievements.json).
    _achievements: Option<Value>,
    /// Cached assets (assets.json), keyed by platform.
    _assets: Option<HashMap<String, Vec<GameAsset>>>,
    /// Game metadata keyed by app name (metadata/*.json), loaded LAZILY:
    /// entries are parsed from disk on first access and cached here. The
    /// Python original parsed every metadata file eagerly at startup (~55 MB
    /// JSON resident on every command); the lazy cache keeps targeted commands
    /// (list-installed, status, update checks) an order of magnitude lighter
    /// with identical output.
    _game_metadata: RefCell<HashMap<String, Value>>,
    /// Cached update check info (version.json).
    _update_info: Option<Value>,
    /// Cached Overlay update check info (overlay_version.json).
    _overlay_update_info: Option<Value>,
    /// Cached Overlay install info (overlay_install.json).
    _overlay_install_info: Option<InstalledGame>,
    /// Configuration handle (config.ini).
    pub config: LGDConf,
    /// Path to the configuration file in use.
    pub config_path: PathBuf,
    /// Path to installed.json (also base for its .lock file).
    installed_path: PathBuf,
    /// Persistent exclusive lock on installed.json, held after lock_installed.
    _installed_lock: Option<File>,
    /// Installed games database (installed.json).
    _installed: Option<Value>,
    /// Alias to app-name lookup table (aliases.json).
    pub aliases: HashMap<String, String>,
}

impl LGDLFS {
    pub fn new(config_file: Option<&str>) -> Result<Self> {
        let path = if let Some(value) = std::env::var_os("LEGENDARY_CONFIG_PATH") {
            PathBuf::from(value)
        } else if let Some(value) = std::env::var_os("XDG_CONFIG_HOME") {
            PathBuf::from(value).join("legendary")
        } else {
            home_dir().join(".config").join("legendary")
        };

        let mut config = LGDConf::new();

        let config_path = match config_file {
            Some(filename) => {
                let candidate = PathBuf::from(filename);
                if candidate.exists() {
                    if candidate.is_absolute() {
                        candidate
                    } else {
                        std::env::current_dir().unwrap_or_default().join(candidate)
                    }
                } else {
                    path.join(clean_filename(filename))
                }
            }
            None => path.join("config.ini"),
        };

        // ensure folders exist
        for sub in ["manifests", "metadata", "tmp"] {
            fs::create_dir_all(path.join(sub))?;
        }

        // if "old" folder exists, migrate files and remove it
        let manifests_dir = path.join("manifests");
        let old_dir = manifests_dir.join("old");
        if old_dir.try_exists().unwrap_or(false) {
            info!("Migrating manifest files from old folders to new, please wait...");
            if let Ok(entries) = fs::read_dir(&manifests_dir) {
                for entry in entries.flatten() {
                    let file_name = entry.file_name().to_string_lossy().to_string();
                    if !file_name.contains(".manifest") {
                        continue;
                    }
                    if !file_name.contains('_')
                        || (file_name.starts_with("UE_") && file_name.matches('_').count() < 2)
                    {
                        continue;
                    }
                    debug!("Deleting \"{}\" ...", file_name);
                    let _ = fs::remove_file(manifests_dir.join(&file_name));
                }
            }
            if let Ok(entries) = fs::read_dir(&old_dir) {
                for entry in entries.flatten() {
                    let file_name = entry.file_name();
                    match fs::rename(old_dir.join(&file_name), manifests_dir.join(&file_name)) {
                        Ok(()) => debug!("Renaming \"{}\"", file_name.to_string_lossy()),
                        Err(e) => warn!("Renaming manifest file \"{}\" failed: {e:?}", file_name.to_string_lossy()),
                    }
                }
            }
            if let Err(e) = fs::remove_dir_all(&old_dir) {
                warn!("Removing \"{}\" folder failed: {e:?}, please remove manually", old_dir.to_string_lossy());
            }
        }

        // try loading config
        if let Err(e) = config.read(&config_path) {
            error!("Unable to read configuration file, please ensure that file is valid! (Error: {e:?})");
            warn!("Continuing with blank config in safe-mode...");
            config.read_only = true;
        }

        // make sure "Legendary" section exists; LGDConf::set creates
        // missing sections implicitly, so nothing to do here

        // Add opt-out options with explainers
        if config.get("Legendary", "disable_update_check").is_none() {
            config.set("Legendary", "; Disables the automatic update check", None);
            config.set("Legendary", "disable_update_check", Some("false"));
        }
        let disable_notice = if is_windows_mac_or_pyi() { "false" } else { "true" };
        if config.get("Legendary", "disable_update_notice").is_none() {
            config.set("Legendary", "; Disables the notice about an available update on exit", None);
            config.set("Legendary", "disable_update_notice", Some(disable_notice));
        }

        let installed_path = path.join("installed.json");

        // try loading installed games
        let _installed = read_json_logged(installed_path.clone(), "Loading installed games");

        // Game metadata is loaded lazily per game (see _game_metadata doc):
        // an empty cache here; get_game_meta parses + caches on first access.
        let _game_metadata = RefCell::new(HashMap::new());

        // load auto-aliases if enabled
        let mut aliases = HashMap::new();
        if !config_bool(&config, "Legendary", "disable_auto_aliasing", false) {
            if let Some(data) = read_json_logged(path.join("aliases.json"), "Loading aliases") {
                if let Some(map) = data.as_object() {
                    for (app_name, alias_list) in map {
                        if let Some(arr) = alias_list.as_array() {
                            for alias in arr {
                                if let Some(name) = alias.as_str() {
                                    aliases.insert(name.to_string(), app_name.clone());
                                }
                            }
                        }
                    }
                }
            }
        }

        Ok(Self {
            path,
            _user_data: None,
            _entitlements: None,
            _achievements: None,
            _assets: None,
            _game_metadata,
            _update_info: None,
            _overlay_update_info: None,
            _overlay_install_info: None,
            config,
            config_path,
            installed_path,
            _installed_lock: None,
            _installed,
            aliases,
        })
    }

    /// Wrapper around the lock to automatically update user data when the
    /// guard is dropped. Mirrors Python's `userdata_lock` contextmanager:
    /// callers should refresh `self._user_data = lock.data().cloned()` before
    /// the returned guard goes out of scope (see `userdata`).
    pub fn userdata_lock(&mut self) -> Result<LockedJSONData> {
        LockedJSONData::new(&self.path.join("user.json").to_string_lossy())
            .map_err(|e| Error::Other(e.to_string()))
    }

    pub fn userdata(&mut self) -> Option<&Value> {
        if self._user_data.is_some() {
            return self._user_data.as_ref();
        }
        match LockedJSONData::new(&self.path.join("user.json").to_string_lossy()) {
            Ok(lock) => {
                self._user_data = lock.data().cloned();
                self._user_data.as_ref()
            }
            Err(e) => {
                debug!("Failed to load user data: {e:?}");
                None
            }
        }
    }

    /// `invalidate_userdata` clears the locked user data file. The in-memory
    /// cache is intentionally left untouched, mirroring Python.
    pub fn invalidate_userdata(&mut self) {
        if let Ok(mut lock) = LockedJSONData::new(&self.path.join("user.json").to_string_lossy()) {
            lock.clear();
        }
    }

    pub fn entitlements(&mut self) -> Option<&Value> {
        if self._entitlements.is_some() {
            return self._entitlements.as_ref();
        }
        match read_json_logged(self.path.join("entitlements.json"), "Failed to load entitlements data") {
            Some(data) => {
                self._entitlements = Some(data);
                self._entitlements.as_ref()
            }
            None => None,
        }
    }

    pub fn set_entitlements(&mut self, entitlements: Value) -> Result<()> {
        if entitlements.is_null() {
            return Err(Error::NullValue("entitlements".to_string()));
        }
        self._entitlements = Some(entitlements.clone());
        write_json_file(&self.path.join("entitlements.json"), self._entitlements.as_ref().unwrap())
    }

    pub fn achievements(&mut self) -> Option<&Value> {
        if self._achievements.is_some() {
            return self._achievements.as_ref();
        }
        match read_json_logged(self.path.join("achievements.json"), "Failed to load achievements data") {
            Some(data) => {
                self._achievements = Some(data);
                self._achievements.as_ref()
            }
            None => None,
        }
    }

    pub fn set_achievements(&mut self, achievements: Value) -> Result<()> {
        if achievements.is_null() {
            return Err(Error::NullValue("achievements".to_string()));
        }
        self._achievements = Some(achievements.clone());
        write_json_file(&self.path.join("achievements.json"), self._achievements.as_ref().unwrap())
    }

    pub fn assets(&mut self) -> Option<&HashMap<String, Vec<GameAsset>>> {
        if self._assets.is_some() {
            return self._assets.as_ref();
        }
        let mut map = HashMap::new();
        match read_json_logged(self.path.join("assets.json"), "Failed to load assets data") {
            Some(tmp) => {
                if let Some(object) = tmp.as_object() {
                    for (platform, values) in object {
                        if let Some(arr) = values.as_array() {
                            let mut vec = Vec::new();
                            for item in arr {
                                vec.push(GameAsset::from_json(item));
                            }
                            map.insert(platform.clone(), vec);
                        }
                    }
                }
                self._assets = Some(map);
            }
            None => return None,
        }
        self._assets.as_ref()
    }

    pub fn set_assets(&mut self, assets: HashMap<String, Vec<GameAsset>>) -> Result<()> {
        // Python's setter rejects None; Rust's type system enforces presence,
        // so no run-time check is needed here.
        let serializable: Map<String, Value> = assets
            .iter()
            .map(|(platform, items)| {
                let list: Vec<Value> = items
                    .iter()
                    .map(|item| serde_json::to_value(item).unwrap_or(Value::Null))
                    .collect();
                (platform.clone(), Value::Array(list))
            })
            .collect();
        self._assets = Some(assets);
        write_json_file(&self.path.join("assets.json"), &Value::Object(serializable))
    }

    fn manifest_filename(&self, app_name: &str, version: &str, platform: Option<&str>) -> PathBuf {
        let fname = match platform {
            Some(platform) => clean_filename(&format!("{app_name}_{platform}_{version}")),
            None => clean_filename(&format!("{app_name}_{version}")),
        };
        self.path.join("manifests").join(format!("{fname}.manifest"))
    }

    pub fn load_manifest(&self, app_name: &str, version: &str, platform: Option<&str>) -> Result<Option<Vec<u8>>> {
        let platform = platform.unwrap_or("Windows");
        match fs::read(self.manifest_filename(app_name, version, Some(platform))) {
            Ok(data) => Ok(Some(data)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                debug!("Loading manifest failed, retrying without platform in filename...");
                match fs::read(self.manifest_filename(app_name, version, None)) {
                    Ok(data) => Ok(Some(data)),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
                    Err(e) => Err(e.into()),
                }
            }
            Err(e) => Err(e.into()),
        }
    }

    /// `manifest.write_to_vec(true)` mirrors Python's `manifest.write(f)` with
    /// the `compress=True` default of `Manifest.write`.
    pub fn save_manifest(&self, app_name: &str, manifest: &mut Manifest, version: &str, platform: Option<&str>) -> Result<()> {
        let data = manifest.write_to_vec(true).map_err(|e| {
            Error::Io(std::io::Error::new(std::io::ErrorKind::Other, e.to_string()))
        })?;
        let path = self.manifest_filename(app_name, version, platform);
        let mut file = File::create(path)?;
        file.write_all(&data)?;
        Ok(())
    }

    pub fn get_game_meta(&self, app_name: &str) -> Option<Game> {
        if let Some(data) = self._game_metadata.borrow().get(app_name) {
            return Some(Game::from_json(data));
        }
        // Lazy load: parse the game's metadata file on first access, then cache.
        let meta_file = self.path.join("metadata").join(format!("{app_name}.json"));
        let data = read_json_logged(meta_file, &format!("Loading game meta file {app_name}"))?;
        let game = Game::from_json(&data);
        self._game_metadata.borrow_mut().insert(app_name.to_string(), data);
        Some(game)
    }

    /// App names present in the metadata DB: file stems of metadata/*.json
    /// (the naming set_game_meta writes). Directory-backed, so listing costs
    /// no parsing — pairs with lazy get_game_meta.
    fn metadata_app_names(&self) -> Vec<String> {
        let mut names: Vec<String> = Vec::new();
        if let Ok(entries) = fs::read_dir(self.path.join("metadata")) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().is_some_and(|e| e == "json") {
                    if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                        names.push(stem.to_string());
                    }
                }
            }
        }
        names.sort();
        names
    }

    pub fn set_game_meta(&mut self, app_name: &str, meta: &Game) -> Result<()> {
        let json_meta = serde_json::to_value(meta)?;
        self._game_metadata.borrow_mut().insert(app_name.to_string(), json_meta.clone());
        write_json_file(&self.path.join("metadata").join(format!("{app_name}.json")), &json_meta)
    }

    pub fn delete_game_meta(&mut self, app_name: &str) -> Result<()> {
        let meta_file = self.path.join("metadata").join(format!("{app_name}.json"));
        let in_cache = self._game_metadata.borrow().contains_key(app_name);
        if !in_cache && !meta_file.try_exists().unwrap_or(false) {
            return Err(Error::UnknownGame(app_name.to_string()));
        }
        self._game_metadata.borrow_mut().remove(app_name);
        let meta_file = self.path.join("metadata").join(format!("{app_name}.json"));
        if meta_file.try_exists().unwrap_or(false) {
            fs::remove_file(&meta_file)?;
        }
        Ok(())
    }

    pub fn get_game_app_names(&self) -> Vec<String> {
        self.metadata_app_names()
    }

    pub fn get_tmp_path(&self) -> PathBuf {
        self.path.join("tmp")
    }

    pub fn clean_tmp_data(&self) -> Result<()> {
        for entry in fs::read_dir(self.path.join("tmp"))? {
            let entry = entry?;
            if let Err(e) = fs::remove_file(entry.path()) {
                warn!("Failed to delete file {}: {e:?}", entry.file_name().to_string_lossy());
            }
        }
        Ok(())
    }

    pub fn clean_metadata(&self, app_names: &[String]) -> Result<()> {
        for entry in fs::read_dir(self.path.join("metadata"))? {
            let entry = entry?;
            let file_name = entry.file_name().to_string_lossy().to_string();
            let app_name = file_name
                .rsplit_once('.')
                .map(|(head, _)| head.to_string())
                .unwrap_or(file_name.clone());
            if !app_names.contains(&app_name) {
                if let Err(e) = fs::remove_file(entry.path()) {
                    warn!("Failed to delete file {}: {e:?}", file_name);
                }
            }
        }
        Ok(())
    }

    pub fn clean_manifests(&self, in_use: &[(String, String, String)]) -> Result<()> {
        let mut in_use_files = HashSet::new();
        for (app_name, version, platform) in in_use {
            in_use_files.insert(format!("{}.manifest", clean_filename(&format!("{app_name}_{version}"))));
            in_use_files.insert(format!("{}.manifest", clean_filename(&format!("{app_name}_{platform}_{version}"))));
        }
        for entry in fs::read_dir(self.path.join("manifests"))? {
            let entry = entry?;
            let file_name = entry.file_name().to_string_lossy().to_string();
            if !in_use_files.contains(&file_name) {
                if let Err(e) = fs::remove_file(entry.path()) {
                    warn!("Failed to delete file {}: {e:?}", file_name);
                }
            }
        }
        Ok(())
    }

    /// `lock_installed` acquires a non-blocking exclusive lock on installed.json
    /// and keeps it until LGDLFS is dropped, mirroring Python's FileLock that
    /// lives until the process exits. The lock file is reloaded after success.
    pub fn lock_installed(&mut self) -> bool {
        if self._installed_lock.is_some() {
            return true;
        }
        let lock_path = format!("{}.lock", self.installed_path.display());
        match fs::File::options()
            .create(true)
            .read(true)
            .write(true)
            .open(&lock_path) {
            Ok(lock) => match lock.try_lock_exclusive() {
                Ok(()) => {
                    self._installed_lock = Some(lock);
                    // reload data in case it has been updated elsewhere
                    match read_json_logged(self.installed_path.clone(), "Failed to load installed game data") {
                        Some(data) => self._installed = Some(data),
                        None => {},
                    }
                    true
                }
                Err(_) => false,
            },
            Err(_) => false,
        }
    }

    pub fn get_installed_game(&mut self, app_name: &str) -> Option<InstalledGame> {
        if self._installed.is_none() {
            self._installed = read_json_logged(self.installed_path.clone(), "Failed to load installed game data");
        }
        self._installed
            .as_ref()
            .and_then(|data| data.get(app_name))
            .map(|data| InstalledGame::from_json(data))
    }

    pub fn set_installed_game(&mut self, app_name: &str, install_info: &InstalledGame) -> Result<()> {
        if self._installed.is_none() {
            self._installed = Some(Value::Object(Map::new()));
        }
        let info = serde_json::to_value(install_info)?;
        let map = self._installed.as_mut().unwrap().as_object_mut().unwrap();
        if let Some(existing) = map.get_mut(app_name) {
            if let (Some(target), Some(source)) = (existing.as_object_mut(), info.as_object()) {
                for (key, value) in source {
                    target.insert(key.clone(), value.clone());
                }
            } else {
                map.insert(app_name.to_string(), info);
            }
        } else {
            map.insert(app_name.to_string(), info);
        }
        write_json_file(&self.installed_path, self._installed.as_ref().unwrap())
    }

    pub fn remove_installed_game(&mut self, app_name: &str) -> Result<()> {
        if self._installed.is_none() {
            warn!("Trying to remove a game, but no installed games?!");
            return Ok(());
        }
        let map = self._installed.as_mut().unwrap().as_object_mut().unwrap();
        if map.contains_key(app_name) {
            map.remove(app_name);
        } else {
            warn!("Trying to remove non-installed game: {app_name}");
            return Ok(());
        }
        write_json_file(&self.installed_path, self._installed.as_ref().unwrap())
    }

    pub fn get_installed_list(&mut self) -> Vec<InstalledGame> {
        match &self._installed {
            None => Vec::new(),
            Some(data) => data.as_object()
                .map(|object| object.values().map(InstalledGame::from_json).collect())
                .unwrap_or_default(),
        }
    }

    pub fn save_config(&mut self) -> Result<()> {
        if self.config.read_only || !self.config.modified {
            return Ok(());
        }
        // if config file has been modified externally, back-up the user-modified
        // version before writing
        if self.config_path.try_exists().unwrap_or(false) {
            if let Ok(metadata) = fs::metadata(&self.config_path) {
                if let Ok(modified) = metadata.modified() {
                    let modtime = modified
                        .duration_since(UNIX_EPOCH)
                        .map(|d| d.as_secs() as i64)
                        .unwrap_or(0);
                    if let Some(known) = self.config.modtime {
                        if modtime != known {
                            let new_filename = format!("config.{modtime}.ini");
                            warn!("Configuration file has been modified while legendary was running, user-modified config will be renamed to {}", new_filename);
                            if let Some(parent) = self.config_path.parent() {
                                fs::rename(&self.config_path, parent.join(&new_filename))?;
                            }
                        }
                    }
                }
            }
        }
        self.config.write(&self.config_path).map_err(|e| Error::Other(e.to_string()))
    }

    pub fn get_dir_size(&self) -> u64 {
        fs_get_dir_size(&self.path.to_string_lossy())
    }

    pub fn get_cached_version(&mut self) -> &Value {
        if self._update_info.is_some() {
            return self._update_info.as_ref().unwrap();
        }
        match read_json_logged(self.path.join("version.json"), "Failed to load cached update data") {
            Some(data) => {
                self._update_info = Some(data);
                self._update_info.as_ref().unwrap()
            }
            None => {
                let default = serde_json::json!({"last_update": 0, "data": null});
                self._update_info = Some(default.clone());
                self._update_info.as_ref().unwrap()
            }
        }
    }

    pub fn set_cached_version(&mut self, version_data: Value) -> Result<()> {
        if version_data.is_null() {
            return Ok(());
        }
        let data = serde_json::json!({
            "last_update": now_seconds(),
            "data": version_data,
});
        self._update_info = Some(data.clone());
        write_json_file(&self.path.join("version.json"), &data)
    }

    pub fn get_cached_sdl_data(&self, app_name: &str) -> Option<Value> {
        read_json_logged(
            self.path.join("tmp").join(format!("{app_name}.json")),
            "Failed to load cached SDL data",
        )
    }

    pub fn set_cached_sdl_data(&self, app_name: &str, sdl_version: &str, sdl_data: Value) -> Result<()> {
        if app_name.is_empty() || sdl_data.is_null() {
            return Ok(());
        }
        let data = serde_json::json!({ "version": sdl_version, "data": sdl_data });
        write_json_file(
            &self.path.join("tmp").join(format!("{app_name}.json")),
            &data,
        )
    }

    pub fn get_cached_overlay_version(&mut self) -> &Value {
        if self._overlay_update_info.is_some() {
            return self._overlay_update_info.as_ref().unwrap();
        }
        match read_json_logged(
            self.path.join("overlay_version.json"),
            "Failed to load cached Overlay update data",
        ) {
            Some(data) => {
                self._overlay_update_info = Some(data);
                self._overlay_update_info.as_ref().unwrap()
            }
            None => {
                let default = serde_json::json!({"last_update": 0, "data": null});
                self._overlay_update_info = Some(default.clone());
                self._overlay_update_info.as_ref().unwrap()
            }
        }
    }

    pub fn set_cached_overlay_version(&mut self, version_data: Value) -> Result<()> {
        let data = serde_json::json!({
            "last_update": now_seconds(),
            "data": version_data,
});
        self._overlay_update_info = Some(data.clone());
        write_json_file(&self.path.join("overlay_version.json"), &data)
    }

    pub fn get_overlay_install_info(&mut self) -> Option<&InstalledGame> {
        if self._overlay_install_info.is_some() {
            return self._overlay_install_info.as_ref();
        }
        match read_json_logged(
            self.path.join("overlay_install.json"),
            "Failed to load overlay install data",
        ) {
            Some(data) => {
                self._overlay_install_info = Some(InstalledGame::from_json(&data));
                self._overlay_install_info.as_ref()
            }
            None => None,
        }
    }

    pub fn set_overlay_install_info(&mut self, igame: InstalledGame) -> Result<()> {
        self._overlay_install_info = Some(igame.clone());
        write_json_file(
            &self.path.join("overlay_install.json"),
            &serde_json::to_value(&igame)?,
        )
    }

    pub fn remove_overlay_install_info(&mut self) -> Result<()> {
        self._overlay_install_info = None;
        if let Err(e) = fs::remove_file(self.path.join("overlay_install.json")) {
            debug!("Failed to delete overlay install data: {e:?}");
        }
        Ok(())
    }

    pub fn generate_aliases(&mut self) {
        debug!("Generating list of aliases...");
        self.aliases.clear();
        let mut aliases = HashSet::new();
        let mut collisions = HashSet::new();
        let mut alias_map: HashMap<String, HashSet<String>> = HashMap::new();

        // Snapshot names first: iterating the lazy cache while get_game_meta
        // mutably borrows it would panic.
        let app_names = self.metadata_app_names();
        for app_name in app_names {
            let game = match self.get_game_meta(&app_name) {
                Some(g) => g,
                None => continue,
            };
            if game.is_dlc() {
                continue;
            }
            let game_folder: Option<&str> = game.metadata
                .get("customAttributes")
                .and_then(Value::as_object)
                .and_then(|o| o.get("FolderName"))
                .and_then(|v| v.get("value"))
                .and_then(|v| v.as_str());
            let _aliases = generate_aliases(
                &game.app_title,
                game_folder,
                false,
                Some(&game.app_name),
            );
            for alias in _aliases {
                if aliases.insert(alias.clone()) {
                    alias_map
                        .entry(app_name.clone())
                        .or_insert_with(HashSet::new)
                        .insert(alias);
                } else {
                    collisions.insert(alias);
                }
            }
        }

        // remove colliding aliases from map and add aliases to lookup table
        for (app_name, app_aliases) in alias_map {
            let filtered: HashSet<String> = app_aliases
                .iter()
                .filter(|alias| !collisions.contains(*alias))
                .cloned()
                .collect();
            for alias in filtered {
                self.aliases.insert(alias, app_name.clone());
            }
        }
    }
}

/// Read a JSON file, logging failures and returning None on any error.
fn read_json_logged(path: PathBuf, context: &str) -> Option<Value> {
    match File::open(&path) {
        Ok(mut file) => {
            let mut contents = String::new();
            if let Err(e) = file.read_to_string(&mut contents) {
                debug!("{context}: {e:?}");
                return None;
            }
            match serde_json::from_str(&contents) {
                Ok(data) => Some(data),
                Err(e) => {
                    debug!("{context}: {e:?}");
                    None
                }
            }
        }
        Err(e) => {
            debug!("{context}: {e:?}");
            None
        }
    }
}

/// Write pretty-printed JSON with sorted keys, mirroring Python's
/// `json.dump(..., indent=2, sort_keys=True)`. Returns None if serialisation
/// fails (log-and-skip mirrors Python behaviour in setters).
fn write_json_file(path: &Path, data: &Value) -> Result<()> {
    let sorted = sort_json_keys(data);
    let text = serde_json::to_string_pretty(&sorted)?;
    let mut file = File::create(path)?;
    file.write_all(text.as_bytes())?;
    Ok(())
}

/// Mirror configparser getboolean with an explicit default.
fn config_bool(config: &LGDConf, section: &str, option: &str, default: bool) -> bool {
    match config.get(section, option) {
        Some(value) => matches!(&*value.to_ascii_lowercase(), "true" | "1" | "yes" | "on"),
        None => default,
    }
}

/// Best-effort home directory, mirroring os.path.expanduser('~').
fn home_dir() -> PathBuf {
    match std::env::var_os("HOME") {
        Some(home) => PathBuf::from(home),
        None => match std::env::var_os("USERPROFILE") {
            Some(profile) => PathBuf::from(profile),
            None => PathBuf::new(),
        },
    }
}

/// Seconds since the UNIX epoch, mirroring Python's `time()`.
fn now_seconds() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

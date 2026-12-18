//! Epic Games Launcher local filesystem state (EPCLFS — Epic Games Launcher LFS).
//!
//! Port of `legendary/lfs/egl.py`. Holds the launcher AppData INI config
//! (`GameUserSettings.ini`) and the ProgramData `.item` game manifests.
//!
//! Deviations:
//! - The `ini` crate re-exports `configparser` 1.x, which lowercases all
//!   section and key names when parsing and writing INI files. Python's
//!   `ConfigParser(optionxform=str)` preserves key case, so exact case
//!   cannot be preserved here; INI lookups are case-insensitive. This is the
//!   same deviation as `src/lfs/wine_helpers.rs` and `src/models/config.rs`.
//! - Manifests are serialised with `serde_json::to_string_pretty`
//!   (2-space indent, sorted keys) instead of Python's
//!   `json.dump(indent=4, sort_keys=True)`; key order is sorted in both.
//! - A missing `GameUserSettings.ini` is not an error on read, mirroring
//!   `ConfigParser.read()`.

use anyhow::{anyhow, bail, Result};
use crate::models::egl::EGLManifest;
use ini::configparser::ini::Ini;
use serde_json::Value;
use std::collections::HashMap;
use std::fs;
use std::io::ErrorKind;
use std::path::PathBuf;

/// Handle over Epic Games Launcher local state, port of Python's `EPCLFS`.
pub struct EPCLFS {
    /// Known encryption keys for JSON user data (AES-256-ECB). Empty, as in Python.
    pub data_keys: Vec<String>,
    /// `%LOCALAPPDATA%\EpicGamesLauncher\Saved\Config\Windows` (Windows only; `None` otherwise).
    pub appdata_path: Option<PathBuf>,
    /// `%PROGRAMDATA%\Epic\EpicGamesLauncher\Data\Manifests` (Windows only; `None` otherwise).
    pub programdata_path: Option<PathBuf>,
    /// Parsed `GameUserSettings.ini`. Note: `configparser` lowercases keys/sections (see module doc).
    pub config: Ini,
    /// Loaded manifests keyed by `AppName`.
    pub manifests: HashMap<String, Value>,
}

impl EPCLFS {
    /// Create a new `EPCLFS`, expanding the Windows environment paths.
    /// On non-Windows both paths are `None`, mirroring Python.
    pub fn new() -> Self {
        let (appdata_path, programdata_path) = if cfg!(windows) {
            (
                std::env::var("LOCALAPPDATA")
                    .ok()
                    .map(|v| PathBuf::from(v).join("EpicGamesLauncher/Saved/Config/Windows")),
                std::env::var("PROGRAMDATA")
                    .ok()
                    .map(|v| PathBuf::from(v).join("Epic/EpicGamesLauncher/Data/Manifests")),
            )
        } else {
            (None, None)
        };

        Self {
            data_keys: Vec::new(),
            appdata_path,
            programdata_path,
            config: Ini::new(),
            manifests: HashMap::new(),
        }
    }

    /// Read `GameUserSettings.ini` from `appdata_path` into `config`.
    /// Errors if the path is unset or not a directory. A missing INI file is
    /// ignored, mirroring `ConfigParser.read()`.
    pub fn read_config(&mut self) -> Result<()> {
        let appdata = self
            .appdata_path
            .as_ref()
            .ok_or_else(|| anyhow!("EGS AppData path is not set"))?;
        if !appdata.is_dir() {
            bail!("EGS AppData path does not exist");
        }

        let ini_path = appdata.join("GameUserSettings.ini");
        match fs::read_to_string(&ini_path) {
            Ok(text) => match self.config.read(text) {
                Ok(_) => Ok(()),
                Err(e) => bail!("failed to read {}: {}", ini_path.display(), e),
            },
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
            Err(e) => bail!("failed to read {}: {}", ini_path.display(), e),
        }
    }

    /// Write `config` to `GameUserSettings.ini` in `appdata_path`.
    /// Errors if the path is unset or not a directory.
    /// Serialises with no spaces around delimiters (`key=value`), matching
    /// Python's `space_around_delimiters=False`.
    pub fn save_config(&self) -> Result<()> {
        let appdata = self
            .appdata_path
            .as_ref()
            .ok_or_else(|| anyhow!("EGS AppData path is not set"))?;
        if !appdata.is_dir() {
            bail!("EGS AppData path does not exist");
        }

        let ini_path = appdata.join("GameUserSettings.ini");
        fs::write(&ini_path, self.config.writes()).map_err(|e| {
            anyhow!("failed to write {}: {}", ini_path.display(), e)
        })
    }

    /// Load `.item` manifests from `programdata_path` into `manifests`.
    /// Errors if the path is unset. A missing directory is a silent return
    /// (no raise), exactly as in Python.
    pub fn read_manifests(&mut self) -> Result<()> {
        let programdata = self
            .programdata_path
            .as_ref()
            .ok_or_else(|| anyhow!("EGS ProgramData path is not set"))?;
        if !programdata.is_dir() {
            return Ok(());
        }

        let mut entries: Vec<_> = fs::read_dir(programdata)?
            .filter_map(|e| e.ok())
            .collect();
        entries.sort_by_key(|e| e.file_name());

        for entry in entries {
            let name = entry.file_name().to_string_lossy().to_string();
            if !name.ends_with(".item") {
                continue;
            }
            let text = fs::read_to_string(entry.path())?;
            let data: Value = serde_json::from_str(&text)?;
            let app_name = data
                .get("AppName")
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow!("manifest {name} is missing AppName"))?;
            self.manifests.insert(app_name.to_string(), data);
        }

        Ok(())
    }

    /// Return all manifests as `EGLManifest` values, reading them lazily on first use.
    pub fn get_manifests(&mut self) -> Result<Vec<EGLManifest>> {
        if self.manifests.is_empty() {
            self.read_manifests()?;
        }
        self.manifests
            .values()
            .map(EGLManifest::from_json)
            .collect::<Result<Vec<_>>>()
    }

    /// Return the manifest for `app_name`, reading manifests lazily if needed.
    pub fn get_manifest(&mut self, app_name: &str) -> Result<EGLManifest> {
        if self.manifests.is_empty() {
            self.read_manifests()?;
        }
        match self.manifests.get(app_name) {
            Some(data) => EGLManifest::from_json(data),
            None => bail!("Cannot find manifest"),
        }
    }

    /// Save `manifest` to `manifests` and to `{installation_guid}.item` in `programdata_path`.
    pub fn set_manifest(&mut self, manifest: &EGLManifest) -> Result<()> {
        let programdata = self
            .programdata_path
            .as_ref()
            .ok_or_else(|| anyhow!("EGS ProgramData path is not set"))?;
        if !programdata.is_dir() {
            bail!("EGS ProgramData path does not exist");
        }

        let manifest_data = manifest.to_json();
        self.manifests
            .insert(manifest.app_name.clone(), manifest_data.clone());

        let path = programdata.join(format!("{}.item", manifest.installation_guid));
        let json = serde_json::to_string_pretty(&manifest_data)?;
        fs::write(&path, json).map_err(|e| anyhow!("failed to write {}: {}", path.display(), e))?;
        Ok(())
    }

    /// Delete the manifest for `app_name` and remove its `.item` file.
    pub fn delete_manifest(&mut self, app_name: &str) -> Result<()> {
        if self.manifests.is_empty() {
            self.read_manifests()?;
        }

        let data = self
            .manifests
            .remove(app_name)
            .ok_or_else(|| anyhow!("AppName is not in manifests!"))?;
        let manifest = EGLManifest::from_json(&data)?;

        let programdata = self
            .programdata_path
            .as_ref()
            .ok_or_else(|| anyhow!("EGS ProgramData path is not set"))?;
        let path = programdata.join(format!("{}.item", manifest.installation_guid));
        fs::remove_file(&path).map_err(|e| anyhow!("failed to remove {}: {}", path.display(), e))?;
        Ok(())
    }
}

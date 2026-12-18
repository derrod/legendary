//! EGL (Epic Games Launcher) manifest models.
//!
//! Port of legendary/models/egl.py.
//! EGLManifest round-trips through from_json / to_json with the same JSON
//! keys (AppName, AppVersionString, bCanRunOffline, ...). from_lgd_game and
//! to_lgd_igame convert between EGL manifests and Game / InstalledGame.

use crate::models::game::{Game, InstalledGame};
use crate::utils::cli::strtobool;
use anyhow::{anyhow, Result};
use serde_json::{Map, Value};
/// An Epic Games Launcher manifest, ported from Python EGLManifest.
#[derive(Debug, Clone, Default)]
pub struct EGLManifest {
    pub app_name: String,
    pub app_version_string: Option<String>,
    pub base_urls: Vec<String>,
    pub build_label: String,
    pub catalog_item_id: String,
    pub namespace: String,
    pub display_name: String,
    pub install_location: String,
    pub install_size: i64,
    pub install_tags: Vec<String>,
    pub installation_guid: String,
    pub launch_command: String,
    pub executable: String,
    pub main_game_appname: String,
    pub app_folder_name: String,
    pub manifest_location: String,
    pub ownership_token: bool,
    pub staging_location: String,
    pub can_run_offline: bool,
    pub is_incomplete_install: bool,
    pub needs_validation: bool,
    pub remainder: Map<String, Value>,
}
fn take_str(map: &mut Map<String, Value>, key: &str) -> Option<String> {
    map.remove(key).and_then(|v| v.as_str().map(|s| s.to_string()))
}

fn take_required_str(map: &mut Map<String, Value>, key: &str) -> Result<String> {
    take_str(map, key).ok_or_else(|| anyhow!("missing {key}"))
}

fn take_str_default(map: &mut Map<String, Value>, key: &str, default: &str) -> String {
    take_str(map, key).unwrap_or_else(|| default.to_string())
}
fn take_str_vec(map: &mut Map<String, Value>, key: &str) -> Vec<String> {
    map.remove(key)
        .and_then(|v| v.as_array().cloned())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default()
}

fn take_i64_default(map: &mut Map<String, Value>, key: &str, default: i64) -> i64 {
    map.remove(key).and_then(|v| v.as_i64()).unwrap_or(default)
}

fn take_bool_default(map: &mut Map<String, Value>, key: &str, default: bool) -> bool {
    map.remove(key).and_then(|v| v.as_bool()).unwrap_or(default)
}
impl EGLManifest {
    /// Parse an EGL manifest from a JSON object, mirroring Python's
    /// from_json. AppName is required; every other field defaults to the
    /// template value when absent.
    pub fn from_json(json: &Value) -> Result<Self> {
        let mut json = json
            .as_object()
            .ok_or_else(|| anyhow!("EGL manifest JSON is not an object"))?
            .clone();

        Ok(Self {
            app_name: take_required_str(&mut json, "AppName")?,
            app_version_string: take_str(&mut json, "AppVersionString"),
            base_urls: take_str_vec(&mut json, "BaseURLs"),
            build_label: take_str_default(&mut json, "BuildLabel", ""),
            catalog_item_id: take_str_default(&mut json, "CatalogItemId", ""),
            namespace: take_str_default(&mut json, "CatalogNamespace", ""),
            display_name: take_str_default(&mut json, "DisplayName", ""),
            install_location: take_str_default(&mut json, "InstallLocation", ""),
            install_size: take_i64_default(&mut json, "InstallSize", 0),
            install_tags: take_str_vec(&mut json, "InstallTags"),
            installation_guid: take_str_default(&mut json, "InstallationGuid", ""),
            launch_command: take_str_default(&mut json, "LaunchCommand", ""),
            executable: take_str_default(&mut json, "LaunchExecutable", ""),
            main_game_appname: take_str_default(&mut json, "MainGameAppName", ""),
            app_folder_name: take_str_default(&mut json, "MandatoryAppFolderName", ""),
            manifest_location: take_str_default(&mut json, "ManifestLocation", ""),
            ownership_token: strtobool(
                take_str(&mut json, "OwnershipToken")
                    .as_deref()
                    .unwrap_or("False"),
            )
            .map_err(|e| anyhow!(e))? != 0,
            staging_location: take_str_default(&mut json, "StagingLocation", ""),
            can_run_offline: take_bool_default(&mut json, "bCanRunOffline", true),
            is_incomplete_install: take_bool_default(&mut json, "bIsIncompleteInstall", false),
            needs_validation: take_bool_default(&mut json, "bNeedsValidation", false),
            remainder: json,
        })
    }

    /// Serialise to a JSON object using the template keys, mirroring
    /// Python's to_json. Explicit fields override the remainder.
    pub fn to_json(&self) -> Value {
        let mut out = template();
        out.extend(self.remainder.clone());
        out.insert("AppName".to_string(), Value::String(self.app_name.clone()));
        out.insert("AppVersionString".to_string(), Value::String(self.app_version_string.clone().unwrap_or_default()));
        out.insert("BaseURLs".to_string(), Value::Array(self.base_urls.iter().map(|s| Value::String(s.clone())).collect()));
        out.insert("BuildLabel".to_string(), Value::String(self.build_label.clone()));
        out.insert("CatalogItemId".to_string(), Value::String(self.catalog_item_id.clone()));
        out.insert("CatalogNamespace".to_string(), Value::String(self.namespace.clone()));
        out.insert("DisplayName".to_string(), Value::String(self.display_name.clone()));
        out.insert("InstallLocation".to_string(), Value::String(self.install_location.clone()));
        out.insert("InstallSize".to_string(), Value::Number(self.install_size.into()));
        out.insert("InstallTags".to_string(), Value::Array(self.install_tags.iter().map(|s| Value::String(s.clone())).collect()));
        out.insert("InstallationGuid".to_string(), Value::String(self.installation_guid.clone()));
        out.insert("LaunchCommand".to_string(), Value::String(self.launch_command.clone()));
        out.insert("LaunchExecutable".to_string(), Value::String(self.executable.clone()));
        out.insert("MainGameAppName".to_string(), Value::String(self.main_game_appname.clone()));
        out.insert("MandatoryAppFolderName".to_string(), Value::String(self.app_folder_name.clone()));
        out.insert("ManifestLocation".to_string(), Value::String(self.manifest_location.clone()));
        out.insert("OwnershipToken".to_string(), Value::String(if self.ownership_token { "true".to_string() } else { "false".to_string() }));
        out.insert("StagingLocation".to_string(), Value::String(self.staging_location.clone()));
        out.insert("bCanRunOffline".to_string(), Value::Bool(self.can_run_offline));
        out.insert("bIsIncompleteInstall".to_string(), Value::Bool(self.is_incomplete_install));
        out.insert("bNeedsValidation".to_string(), Value::Bool(self.needs_validation));
        Value::Object(out)
    }

    /// Build an EGL manifest from a Game and its InstalledGame metadata,
    /// mirroring Python's from_lgd_game.
    pub fn from_lgd_game(game: &Game, igame: &InstalledGame) -> Self {
        Self {
            app_name: game.app_name.clone(),
            app_version_string: Some(igame.version.clone()),
            base_urls: igame.base_urls.clone(),
            build_label: "Live".to_string(),
            catalog_item_id: game.catalog_item_id().unwrap_or_default(),
            namespace: game.namespace().unwrap_or_default(),
            display_name: igame.title.clone(),
            install_location: igame.install_path.clone(),
            install_size: igame.install_size,
            install_tags: igame.install_tags.clone(),
            installation_guid: igame.egl_guid.clone(),
            launch_command: igame.launch_parameters.clone(),
            executable: igame.executable.clone(),
            main_game_appname: game.app_name.clone(),
            app_folder_name: game
                .metadata
                .get("customAttributes")
                .and_then(|v| v.as_object())
                .and_then(|v| v.get("FolderName"))
                .and_then(|v| v.as_object())
                .and_then(|v| v.get("value"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            manifest_location: format!("{}/.egstore", igame.install_path),
            ownership_token: igame.requires_ot,
            staging_location: format!("{}/.egstore/bps", igame.install_path),
            can_run_offline: igame.can_run_offline,
            is_incomplete_install: false,
            needs_validation: igame.needs_verification,
            remainder: Default::default(),
        }
    }

    /// Convert back to an InstalledGame, mirroring Python's
    /// to_lgd_igame. is_dlc is false and platform defaults to Windows.
    pub fn to_lgd_igame(&self) -> InstalledGame {
        InstalledGame {
            app_name: self.app_name.clone(),
            install_path: self.install_location.clone(),
            title: self.display_name.clone(),
            version: self.app_version_string.clone().unwrap_or_default(),
            base_urls: self.base_urls.clone(),
            can_run_offline: self.can_run_offline,
            egl_guid: self.installation_guid.clone(),
            executable: self.executable.clone(),
            install_size: self.install_size,
            install_tags: self.install_tags.clone(),
            is_dlc: false,
            launch_parameters: self.launch_command.clone(),
            manifest_path: self.manifest_location.clone(),
            needs_verification: self.needs_validation,
            platform: "Windows".to_string(),
            prereq_info: None,
            uninstaller: None,
            requires_ot: self.ownership_token,
            save_path: None,
            is_preloaded: false,
        }
    }
}

/// Default template values matching Python's _template (keys not stored
/// on the struct itself keep their constant defaults here).
fn template() -> Map<String, Value> {
        serde_json::json!({
            "AppCategories": ["public", "games", "applications"],
            "AppName": "",
            "AppVersionString": "",
            "BaseURLs": [],
            "BuildLabel": "",
            "CatalogItemId": "",
            "CatalogNamespace": "",
            "ChunkDbs": [],
            "CompatibleApps": [],
            "DisplayName": "",
            "FormatVersion": 0,
            "FullAppName": "",
            "HostInstallationGuid": "",
            "InstallComponents": [],
            "InstallLocation": "",
            "InstallSessionId": "",
            "InstallSize": 0,
            "InstallTags": [],
            "InstallationGuid": "",
            "LaunchCommand": "",
            "LaunchExecutable": "",
            "MainGameAppName": "",
            "MainWindowProcessName": "",
            "MandatoryAppFolderName": "",
            "ManifestLocation": "",
            "OwnershipToken": "",
            "PrereqIds": [],
            "ProcessNames": [],
            "StagingLocation": "",
            "TechnicalType": "",
            "VaultThumbnailUrl": "",
            "VaultTitleText": "",
            "bCanRunOffline": true,
            "bIsApplication": true,
            "bIsExecutable": true,
            "bIsIncompleteInstall": false,
            "bIsManaged": false,
            "bNeedsValidation": false,
            "bRequiresAuth": true,
        })
        .as_object()
        .expect("template is an object")
        .clone()
}


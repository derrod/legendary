//! Game, install and save-game models, ported from legendary/models/game.py.
//!
//! Game and InstalledGame carry #[derive(Serialize)] so they can be
//! (de)serialized to JSON the same way the Python code does
//! (Game.__dict__, InstalledGame persisted by lfs/lgndry). Field names
//! are snake_case, matching the Python JSON keys verbatim.
//!
//! Deviations:
//! * SaveGameStatus/VerifyResult are serialized by serde as variant names
//!   (strings); Python's Enum carries integer values (0..=3). Use
//!   status as i32 / result as i32 when the numeric value is needed.
//! * Achievements sub-structures (achievement sets, platinum rarity,
//!   individual achievements) are kept as raw serde_json::Value, mirroring
//!   Python storing the parsed JSON sub-dicts verbatim.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;

fn as_str(value: &serde_json::Value, key: &str) -> String {
    value
        .get(key)
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string()
}

fn str_array(value: &serde_json::Value, key: &str) -> Vec<String> {
    value
        .get(key)
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default()
}

/// True only when the JSON value is the boolean true — matches Python's
/// json.get(key, False) is True.
fn bool_true(value: &serde_json::Value, key: &str) -> bool {
    value.get(key).and_then(|v| v.as_bool()).unwrap_or(false)
}

/// App asset data.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GameAsset {
    pub app_name: String,
    pub asset_id: String,
    pub build_version: String,
    pub catalog_item_id: String,
    pub label_name: String,
    pub namespace: String,
    pub metadata: serde_json::Value,
    pub sidecar_rev: i64,
}

impl Default for GameAsset {
    fn default() -> Self {
        Self {
            app_name: String::new(),
            asset_id: String::new(),
            build_version: String::new(),
            catalog_item_id: String::new(),
            label_name: String::new(),
            namespace: String::new(),
            metadata: serde_json::Value::Object(serde_json::Map::new()),
            sidecar_rev: 0,
        }
    }
}

impl GameAsset {
    pub fn from_egs_json(value: &serde_json::Value) -> Self {
        Self {
            app_name: as_str(value, "appName"),
            asset_id: as_str(value, "assetId"),
            build_version: as_str(value, "buildVersion"),
            catalog_item_id: as_str(value, "catalogItemId"),
            label_name: as_str(value, "labelName"),
            namespace: as_str(value, "namespace"),
            metadata: value
                .get("metadata")
                .cloned()
                .unwrap_or_else(|| serde_json::Value::Object(serde_json::Map::new())),
            sidecar_rev: value.get("sidecarRvn").and_then(|v| v.as_i64()).unwrap_or(0),
        }
    }

    pub fn from_json(value: &serde_json::Value) -> Self {
        Self {
            app_name: as_str(value, "app_name"),
            asset_id: as_str(value, "asset_id"),
            build_version: as_str(value, "build_version"),
            catalog_item_id: as_str(value, "catalog_item_id"),
            label_name: as_str(value, "label_name"),
            namespace: as_str(value, "namespace"),
            metadata: value
                .get("metadata")
                .cloned()
                .unwrap_or_else(|| serde_json::Value::Object(serde_json::Map::new())),
            sidecar_rev: value.get("sidecar_rev").and_then(|v| v.as_i64()).unwrap_or(0),
        }
    }
}

/// App sidecar data.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Sidecar {
    pub config: serde_json::Value,
    pub rev: i64,
}

impl Sidecar {
    pub fn from_json(value: &serde_json::Value) -> Self {
        Self {
            config: value
                .get("config")
                .cloned()
                .unwrap_or_else(|| serde_json::Value::Object(serde_json::Map::new())),
            rev: value.get("rev").and_then(|v| v.as_i64()).unwrap_or(0),
        }
    }
}

/// Achievement data as returned by the EGS achievements endpoint.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Achievements {
    pub namespace: String,
    pub total_achievements: i64,
    pub total_product_xp: i64,
    pub achievement_sets: Vec<serde_json::Value>,
    pub platinum_rarity: serde_json::Value,
    pub achievements: Vec<serde_json::Value>,
}

impl Achievements {
    pub fn from_egs_json(value: &serde_json::Value) -> Self {
        let record = value
            .get("data")
            .and_then(|v| v.get("Achievement"))
            .and_then(|v| v.get("productAchievementsRecordBySandbox"))
            .unwrap_or(&serde_json::Value::Null);
        Self {
            namespace: as_str(record, "sandboxId"),
            total_achievements: record.get("totalAchievements").and_then(|v| v.as_i64()).unwrap_or(0),
            total_product_xp: record.get("totalProductXP").and_then(|v| v.as_i64()).unwrap_or(0),
            achievement_sets: record
                .get("achievementSets")
                .and_then(|v| v.as_array())
                .map(|arr| arr.iter().cloned().collect())
                .unwrap_or_default(),
            platinum_rarity: record
                .get("platinumRarity")
                .cloned()
                .unwrap_or_else(|| serde_json::Value::Object(serde_json::Map::new())),
            achievements: record
                .get("achievements")
                .and_then(|v| v.as_array())
                .map(|arr| arr.iter().cloned().collect())
                .unwrap_or_default(),
        }
    }

    pub fn from_json(value: &serde_json::Value) -> Self {
        Self {
            namespace: as_str(value, "namespace"),
            total_achievements: value.get("total_achievements").and_then(|v| v.as_i64()).unwrap_or(0),
            total_product_xp: value.get("total_product_xp").and_then(|v| v.as_i64()).unwrap_or(0),
            achievement_sets: value
                .get("achievement_sets")
                .and_then(|v| v.as_array())
                .map(|arr| arr.iter().cloned().collect())
                .unwrap_or_default(),
            platinum_rarity: value
                .get("platinum_rarity")
                .cloned()
                .unwrap_or_else(|| serde_json::Value::Object(serde_json::Map::new())),
            achievements: value
                .get("achievements")
                .and_then(|v| v.as_array())
                .map(|arr| arr.iter().cloned().collect())
                .unwrap_or_default(),
        }
    }
}

/// Combination of app asset and app metadata as stored on disk.
#[derive(Debug, Clone, Serialize)]
pub struct Game {
    pub app_name: String,
    pub app_title: String,
    pub asset_infos: HashMap<String, GameAsset>,
    pub base_urls: Vec<String>,
    pub metadata: serde_json::Value,
    pub sidecar: Option<Sidecar>,
    pub achievements: Option<Achievements>,
}

impl Game {
    pub fn app_version(&self, platform: &str) -> Option<&str> {
        self.asset_infos.get(platform).map(|a| a.build_version.as_str())
    }

    pub fn is_dlc(&self) -> bool {
        self.metadata
            .is_object()
            && self.metadata.get("mainGameItem").is_some()
    }

    pub fn is_ubisoft_game(&self) -> bool {
        matches!(
            self.third_party_store().as_deref(),
            Some("ubisoftconnect")
        )
    }

    pub fn is_origin_game(&self) -> bool {
        matches!(
            self.third_party_store().as_deref(),
            Some("origin") | Some("the ea app")
        )
    }

    pub fn third_party_store(&self) -> Option<String> {
        let custom_attributes = self.metadata.get("customAttributes")?.as_object()?;
        let get_value = |key: &str| {
            custom_attributes
                .get(key)
                .and_then(|v| v.get("value"))
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
        };
        let store = get_value("ThirdPartyManagedApp");
        if matches!(&store, Some(s) if !s.is_empty()) {
            return store;
        }
        get_value("ThirdPartyManagedProvider")
    }

    pub fn partner_link_type(&self) -> Option<String> {
        self.metadata
            .get("customAttributes")?
            .as_object()?
            .get("partnerLinkType")?
            .get("value")?
            .as_str()
            .map(|s| s.to_string())
    }

    pub fn partner_link_id(&self) -> Option<String> {
        self.metadata
            .get("customAttributes")?
            .as_object()?
            .get("partnerLinkId")?
            .get("value")?
            .as_str()
            .map(|s| s.to_string())
    }

    pub fn supports_cloud_saves(&self) -> bool {
        self.metadata
            .get("customAttributes")
            .and_then(|v| v.get("CloudSaveFolder"))
            .map_or(false, |v| !v.is_null())
    }

    pub fn supports_mac_cloud_saves(&self) -> bool {
        self.metadata
            .get("customAttributes")
            .and_then(|v| v.get("CloudSaveFolder_MAC"))
            .map_or(false, |v| !v.is_null())
    }

    pub fn additional_command_line(&self) -> Option<String> {
        self.metadata
            .get("customAttributes")?
            .as_object()?
            .get("AdditionalCommandLine")?
            .get("value")?
            .as_str()
            .map(|s| s.to_string())
    }

    pub fn is_launchable_addon(&self) -> bool {
        self.metadata
            .get("categories")
            .and_then(|v| v.as_array())
            .map(|arr| arr.iter().any(|m| m.get("path").and_then(|v| v.as_str()) == Some("addons/launchable")))
            .unwrap_or(false)
    }

    pub fn catalog_item_id(&self) -> Option<String> {
        self.metadata.get("id").and_then(|v| v.as_str()).map(|s| s.to_string())
    }

    pub fn namespace(&self) -> Option<String> {
        self.metadata
            .get("namespace")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
    }

    pub fn from_json(value: &serde_json::Value) -> Self {
        let metadata = value
            .get("metadata")
            .cloned()
            .unwrap_or_else(|| serde_json::Value::Object(serde_json::Map::new()));
        let mut asset_infos = HashMap::new();
        if let Some(infos) = value.get("asset_infos").and_then(|v| v.as_object()) {
            for (k, v) in infos {
                asset_infos.insert(k.clone(), GameAsset::from_json(v));
            }
        } else {
            // Migrate old asset_info to new asset_infos
            asset_infos.insert(
                "Windows".to_string(),
                GameAsset::from_json(
                    value
                        .get("asset_info")
                        .unwrap_or(&serde_json::Value::Object(serde_json::Map::new())),
                ),
            );
        }
        let sidecar = value
            .get("sidecar")
            .filter(|v| !v.is_null())
            .map(Sidecar::from_json);
        let achievements = value
            .get("achievements")
            .filter(|v| !v.is_null())
            .map(Achievements::from_json);
        let base_urls = str_array(value, "base_urls");
        Self {
            app_name: as_str(value, "app_name"),
            app_title: as_str(value, "app_title"),
            metadata,
            asset_infos,
            base_urls,
            sidecar,
            achievements,
        }
    }
}

/// Local metadata for an installed app.
/// Persisted as JSON by lfs/lgndry; field names match the Python JSON keys
/// exactly for compatibility.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstalledGame {
    pub app_name: String,
    pub install_path: String,
    pub title: String,
    pub version: String,
    pub base_urls: Vec<String>,
    pub can_run_offline: bool,
    pub egl_guid: String,
    pub executable: String,
    pub install_size: i64,
    pub install_tags: Vec<String>,
    pub is_dlc: bool,
    pub launch_parameters: String,
    pub manifest_path: String,
    pub needs_verification: bool,
    pub platform: String,
    pub prereq_info: Option<serde_json::Value>,
    pub uninstaller: Option<serde_json::Value>,
    pub requires_ot: bool,
    pub save_path: Option<String>,
    pub is_preloaded: bool,
}

impl InstalledGame {
    pub fn from_json(value: &serde_json::Value) -> Self {
        Self {
            app_name: as_str(value, "app_name"),
            install_path: as_str(value, "install_path"),
            title: as_str(value, "title"),
            version: as_str(value, "version"),
            base_urls: str_array(value, "base_urls"),
            can_run_offline: bool_true(value, "can_run_offline"),
            egl_guid: as_str(value, "egl_guid"),
            executable: as_str(value, "executable"),
            install_size: value.get("install_size").and_then(|v| v.as_i64()).unwrap_or(0),
            install_tags: str_array(value, "install_tags"),
            is_dlc: bool_true(value, "is_dlc"),
            launch_parameters: as_str(value, "launch_parameters"),
            manifest_path: as_str(value, "manifest_path"),
            needs_verification: bool_true(value, "needs_verification"),
            platform: value.get("platform").and_then(|v| v.as_str()).unwrap_or("Windows").to_string(),
            prereq_info: value.get("prereq_info").cloned(),
            uninstaller: value.get("uninstaller").cloned(),
            requires_ot: bool_true(value, "requires_ot"),
            save_path: value.get("save_path").and_then(|v| v.as_str()).map(|s| s.to_string()),
            is_preloaded: bool_true(value, "is_preloaded"),
        }
    }
}

/// Metadata for a cloud save manifest.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SaveGameFile {
    pub app_name: String,
    pub filename: String,
    pub manifest_name: String,
    pub datetime: Option<chrono::DateTime<chrono::Utc>>,
}

/// Save-game age comparison.
/// Python enum values: LOCAL_NEWER = 0, REMOTE_NEWER = 1, SAME_AGE = 2,
/// NO_SAVE = 3. Serde serializes these as variant names (strings); use
/// status as i32 for the numeric value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum SaveGameStatus {
    LocalNewer = 0,
    RemoteNewer = 1,
    SameAge = 2,
    NoSave = 3,
}

/// File verification result.
/// Python enum values: HASH_MATCH = 0, HASH_MISMATCH = 1, FILE_MISSING = 2,
/// OTHER_ERROR = 3. Serde serializes these as variant names (strings); use
/// result as i32 for the numeric value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum VerifyResult {
    HashMatch = 0,
    HashMismatch = 1,
    FileMissing = 2,
    OtherError = 3,
}

/// Parameters for launching a game.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LaunchParameters {
    // game-supplied parameters
    pub game_parameters: Vec<serde_json::Value>,
    pub game_executable: String,
    pub game_directory: String,
    // EGL parameters (auth, ovt, etc.)
    pub egl_parameters: Vec<serde_json::Value>,
    // command line before executable (WINE, gamemode, etc.)
    pub launch_command: Vec<serde_json::Value>,
    // working directory for launched process
    pub working_directory: String,
    // user and environment supplied options
    pub user_parameters: Vec<serde_json::Value>,
    pub environment: serde_json::Value,
    pub pre_launch_command: String,
    pub pre_launch_wait: bool,
}

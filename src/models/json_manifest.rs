//! JSON manifest reader, ported from legendary/models/json_manifest.py.
//!
//! JSONManifest reads Epic's JSON-based manifests and converts them into
//! the shared Manifest / ManifestMeta / CDL / FML types from models::manifest.
//! Numbers are stored in a strange base-1000 little-endian string format
//! (blob_to_num) and GUIDs as hex strings parsed big-endian (guid_from_json).
//!
//! Deviations:
//! * Python's deepcopy of the parsed JSON is a clone of the owned Value;
//!   keys are popped out as each section is read, mirroring Python.
//! * The "Did not read JSON keys" notice is emitted via log::warn.
//! * write() sets the version to 18 (high enough for binary serialisation)
//!   and returns; the actual binary serialisation is Manifest::write.

use anyhow::{anyhow, bail, Result};
use serde_json::{Map, Value};

use crate::models::manifest::{CDL, ChunkInfo, ChunkPart, CustomFields, FML, FileManifest, Manifest, ManifestMeta};

/// The JSON manifest uses a strange format for storing numbers:
pub fn blob_to_num(in_str: &str) -> Result<u64> {
    let mut num: u64 = 0;
    let mut shift: u32 = 0;
    let mut i = 0usize;
    while i + 3 <= in_str.len() {
        let digit: u64 = in_str[i..i + 3].parse()?;
        num = num.checked_add(digit.checked_shl(shift).ok_or_else(|| anyhow!("blob shift overflow"))?)
            .ok_or_else(|| anyhow!("blob num overflow"))?;
        shift += 8;
        i += 3;
    }
    Ok(num)
}

/// Parse a GUID hex string (e.g. "0A0B0C0D0E0F10111213141516171819") into
pub fn guid_from_json(in_str: &str) -> Result<[u32; 4]> {
    let bytes = hex::decode(in_str)?;
    if bytes.len() != 16 {
        bail!("GUID hex must be 16 bytes, got {}", bytes.len());
    }
    Ok([
        u32::from_be_bytes(bytes[0..4].try_into()?),
        u32::from_be_bytes(bytes[4..8].try_into()?),
        u32::from_be_bytes(bytes[8..12].try_into()?),
        u32::from_be_bytes(bytes[12..16].try_into()?),
    ])
}

/// A JSON-based manifest reader, ported from Python JSONManifest.
#[derive(Debug, Clone, Default)]
pub struct JSONManifest {
    pub data: Vec<u8>,
    pub stored_as: u8,
    pub version: u32,
    pub json_data: Option<Value>,
}

impl JSONManifest {
    /// Read raw manifest bytes into a JSONManifest, parsing the JSON and
    /// the manifest version, mirroring Python's read.
    pub fn read(manifest: &[u8]) -> Result<Self> {
        let json_data: Value = serde_json::from_slice(manifest)?;
        let json_obj = json_data
            .as_object()
            .ok_or_else(|| anyhow!("JSON manifest is not an object"))?
            .clone();
        let version = blob_to_num(json_obj.get("ManifestFileVersion")
            .and_then(|v| v.as_str())
            .unwrap_or("013000000000"))?;
        Ok(Self {
            data: manifest.to_vec(),
            stored_as: 0,
            version: version as u32,
            json_data: Some(json_data),
        })
    }

    /// Read a full manifest: parse JSON, then populate meta / CDL / FML /
    /// custom fields, mirroring Python's read_all. Returns a Manifest.
    pub fn read_all(manifest: &[u8]) -> Result<Manifest> {
        let mut _m = Self::read(manifest)?;
        let mut tmp = _m.json_data.take()
            .ok_or_else(|| anyhow!("JSON manifest has no json data"))?;
        let mut tmp_obj = tmp
            .as_object_mut()
            .ok_or_else(|| anyhow!("JSON manifest root is not an object"))?;

        let mut out = Manifest::new();
        out.version = _m.version;
        out.stored_as = _m.stored_as;
        out.data = Vec::new();

        out.meta = JSONManifestMeta::read(&mut tmp_obj)?;
        out.chunk_data_list = JSONCDL::read(&mut tmp_obj, _m.version)?;
        out.file_manifest_list = JSONFML::read(&mut tmp_obj)?;

        out.custom_fields = CustomFields::new();
        if let Some(Value::Object(cf)) = tmp_obj.remove("CustomFields") {
            for (k, v) in cf {
                if let Some(s) = v.as_str() {
                    out.custom_fields.set(k, s.to_string());
                }
            }
        }

        if !tmp_obj.is_empty() {
            let keys: Vec<String> = tmp_obj.keys().cloned().collect();
            log::warn!("Did not read JSON keys: {:?}", keys);
        }

        Ok(out)
    }

    /// Set the serialisation version high enough for a binary manifest,
    /// mirroring Python's write. The actual binary serialisation is
    /// performed by Manifest::write on the returned Manifest.
    pub fn write(&mut self) {
        self.version = 18;
    }
}

/// ManifestMeta read from a JSON object, ported from JSONManifestMeta.read.
impl JSONManifestMeta {
    pub fn read(json_data: &mut Map<String, Value>) -> Result<ManifestMeta> {
        let mut meta = ManifestMeta::new();
        meta.feature_level = blob_to_num(json_data.get("ManifestFileVersion")
            .and_then(|v| v.as_str()).unwrap_or("013000000000"))? as u32;
        meta.is_file_data = take_bool(json_data, "bIsFileData", false);
        meta.app_id = blob_to_num(json_data.get("AppID")
            .and_then(|v| v.as_str()).unwrap_or("000000000000"))? as u32;
        meta.app_name = take_str_opt(json_data, "AppNameString");
        meta.build_version = take_str_opt(json_data, "BuildVersionString");
        meta.launch_exe = take_str_opt(json_data, "LaunchExeString");
        meta.launch_command = take_str_opt(json_data, "LaunchCommand");
        meta.prereq_ids = take_str_arr(json_data, "PrereqIds");
        meta.prereq_name = take_str_opt(json_data, "PrereqName");
        meta.prereq_path = take_str_opt(json_data, "PrereqPath");
        meta.prereq_args = take_str_opt(json_data, "PrereqArgs");
        Ok(meta)
    }
}

fn take_str_opt(map: &mut Map<String, Value>, key: &str) -> String {
    map.remove(key).and_then(|v| v.as_str().map(|s| s.to_string())).unwrap_or_default()
}

fn take_bool(map: &mut Map<String, Value>, key: &str, default: bool) -> bool {
    map.remove(key).and_then(|v| v.as_bool()).unwrap_or(default)
}

fn take_str_arr(map: &mut Map<String, Value>, key: &str) -> Vec<String> {
    map.remove(key).and_then(|v| v.as_array().cloned()).map(|arr| {
        arr.iter().filter_map(|v| v.as_str().map(|s| s.to_string())).collect()
    }).unwrap_or_default()
}

/// CDL read from a JSON object, ported from JSONCDL.read.
impl JSONCDL {
    pub fn read(json_data: &mut Map<String, Value>, manifest_version: u32) -> Result<CDL> {
        let mut cdl = CDL::new();
        let cfl = take_obj(json_data, "ChunkFilesizeList")?;
        let chl = take_obj(json_data, "ChunkHashList")?;
        let csl = take_obj(json_data, "ChunkShaList")?;
        let dgl = take_obj(json_data, "DataGroupList")?;
        cdl.count = cfl.len() as u32;
        let guids: Vec<String> = cfl.keys().cloned().collect();
        for guid in guids {
            let mut ci = ChunkInfo::new(manifest_version);
            ci.guid = guid_from_json(&guid)?;
            ci.file_size = blob_to_num(get_str(&cfl, &guid)?)? as i64;
            ci.hash = blob_to_num(get_str(&chl, &guid)?)?;
            ci.sha_hash = hex20(get_str(&csl, &guid)?)?;
            ci.set_group_num(blob_to_num(get_str(&dgl, &guid)?)? as u8);
            ci.window_size = 1024 * 1024;
            cdl.elements.push(ci);
        }
        for (name, leftover) in [("ChunkFilesizeList", &cfl), ("ChunkHashList", &chl), ("ChunkShaList", &csl), ("DataGroupList", &dgl)] {
            if !leftover.is_empty() {
                log::warn!("Non-consumed CDL stuff: {name}");
            }
        }
        Ok(cdl)
    }
}

fn take_obj(map: &mut Map<String, Value>, key: &str) -> Result<Map<String, Value>> {
    match map.remove(key) {
        Some(v) => v.as_object().cloned().ok_or_else(|| anyhow!("{key} is not an object")),
        None => Err(anyhow!("missing {key}")),
    }
}

fn get_str<'a>(map: &'a Map<String, Value>, key: &str) -> Result<&'a str> {
    map.get(key).and_then(|v| v.as_str()).ok_or_else(|| anyhow!("missing {key}"))
}

fn hex20(s: &str) -> Result<[u8; 20]> {
    let bytes = hex::decode(s)?;
    if bytes.len() != 20 {
        bail!("sha hash must be 20 bytes, got {}", bytes.len());
    }
    let mut out = [0u8; 20];
    out.copy_from_slice(&bytes);
    Ok(out)
}

/// FML read from a JSON object, ported from JSONFML.read.
impl JSONFML {
    pub fn read(json_data: &mut Map<String, Value>) -> Result<FML> {
        let mut fml = FML::new();
        let fml_list = take_arr(json_data, "FileManifestList")?;
        fml.count = fml_list.len() as u32;
        for fmj in fml_list {
            let mut fm_obj = fmj.as_object().cloned().ok_or_else(|| anyhow!("FileManifest entry is not an object"))?;
            let mut fm = FileManifest {
                filename: take_str_opt_map(&fm_obj, "Filename"),
                symlink_target: String::new(),
                hash: hex20(get_str(&fm_obj, "FileHash")?)?.to_vec(),
                flags: (take_bool_map(&fm_obj, "bIsReadOnly") as u8)
                    | (take_bool_map(&fm_obj, "bIsCompressed") as u8) << 1
                    | (take_bool_map(&fm_obj, "bIsUnixExecutable") as u8) << 2,
                install_tags: take_str_arr_map(&fm_obj, "InstallTags"),
                chunk_parts: Vec::new(),
                file_size: 0,
                hash_md5: Vec::new(),
                mime_type: String::new(),
                hash_sha256: Vec::new(),
            };
            let mut offset: u32 = 0;
            let parts = take_arr(&mut fm_obj, "FileChunkParts")?;
            for cpj in parts {
                let cp_obj = cpj.as_object().cloned().unwrap_or_default();
                let cp = ChunkPart::new(
                    guid_from_json(get_str(&cp_obj, "Guid")?)?,
                    blob_to_num(get_str(&cp_obj, "Offset")?)? as u32,
                    blob_to_num(get_str(&cp_obj, "Size")?)? as u32,
                    offset,
                );
                fm.file_size = fm.file_size.checked_add(cp.size as u64).ok_or_else(|| anyhow!("file size overflow"))?;
                if !cp_obj.is_empty() {
                    let keys: Vec<String> = cp_obj.keys().cloned().collect();
                    log::warn!("Non-read ChunkPart keys: {:?}", keys);
                }
                let cp_size = cp.size; // capture before move
                fm.chunk_parts.push(cp);
                offset = offset.checked_add(cp_size).ok_or_else(|| anyhow!("offset overflow"))?;
            }
            if !fm_obj.is_empty() {
                let keys: Vec<String> = fm_obj.keys().cloned().collect();
                log::warn!("Non-read FileManifest keys: {:?}", keys);
            }
            fml.elements.push(fm);
        }
        Ok(fml)
    }
}

fn take_arr(map: &mut Map<String, Value>, key: &str) -> Result<Vec<Value>> {
    match map.remove(key) {
        Some(v) => v.as_array().cloned().ok_or_else(|| anyhow!("{key} is not an array")),
        None => Err(anyhow!("missing {key}")),
    }
}

fn take_str_opt_map(map: &Map<String, Value>, key: &str) -> String {
    map.get(key).and_then(|v| v.as_str().map(|s| s.to_string())).unwrap_or_default()
}

fn take_bool_map(map: &Map<String, Value>, key: &str) -> bool {
    map.get(key).and_then(|v| v.as_bool()).unwrap_or(false)
}

fn take_str_arr_map(map: &Map<String, Value>, key: &str) -> Vec<String> {
    map.get(key).and_then(|v| v.as_array()).map(|arr| {
        arr.iter().filter_map(|v| v.as_str().map(|s| s.to_string())).collect()
    }).unwrap_or_default()
}

/// Unit-struct namespaces mirroring Python's JSONManifestMeta / JSONCDL / JSONFML
#[derive(Debug, Clone, Default)]
pub struct JSONManifestMeta;

#[derive(Debug, Clone, Default)]
pub struct JSONCDL;

#[derive(Debug, Clone, Default)]
pub struct JSONFML;


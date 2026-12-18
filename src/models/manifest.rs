//! Epic manifest binary format, ported from legendary/models/manifest.py.
//!
//! This is the central shared type module: Manifest, ManifestMeta,
//! ManifestComparison and the chunk/file/list containers (CDL,
//! FML, ChunkInfo, FileManifest, ChunkPart, CustomFields).
//!
//! Deviations from the Python reference:
//! * f-strings are read/written through read_fstring / write_fstring
//!   operating on any Read/Write (UTF-16LE for the wide form).
//! * Ordered maps are backed by a Vec (CustomFields) because no
//!   indexmap crate is a direct dependency; iteration order matches Python
//!   dict insertion order, which the binary serialisation relies on.
//! * GUIDs are stored as [u32; 4]; guid_str() / guid_num() mirror
//!   Python properties and are computed lazily.
//! * Manifest.decrypt uses hand-rolled AES-128 GCM (see models::chunk)
//!   for encrypted manifests.
//!
//! Byte-compatibility: serialisation produced by Manifest::write,
//! CDL::write, FML::write / CustomFields::write matches the
//! Python implementation field-for-field (same magic, ordering, endianness,
//! f-string encoding and header sizes).

use crate::models::chunk::aes_gcm_decrypt;
use anyhow::{bail, Result};
use base64::Engine;
use sha1::{Digest, Sha1};
use std::collections::HashMap;
use std::collections::HashSet;
use std::io::{self, Read, Seek, SeekFrom, Write};

/// Magic value identifying Epic manifest binary format.
pub const MANIFEST_MAGIC: u32 = 0x44BE_C00C;
/// Default serialisation version used when writing manifests.
pub const DEFAULT_SERIALISATION_VERSION: u32 = 17;
/// Manifest header size (41 bytes, matching Python).
pub const MANIFEST_HEADER_SIZE: u32 = 41;
/// Maximum target serialisation version (clamped during writing).
const MAX_TARGET_VERSION: u32 = 24;

/// Read a length-prefixed f-string from bio.
///
/// Mirrors Python read_fstring. A negative length indicates a UTF-16LE
/// encoded string (length is the character count); a positive length is an
/// ASCII string. A zero length is the empty string.
pub fn read_fstring<R: Read>(bio: &mut R) -> Result<String> {
    let mut len_b = [0u8; 4];
    bio.read_exact(&mut len_b)?;
    let length = i32::from_le_bytes(len_b);

    if length < 0 {
        // UTF-16LE: length is #characters, negated and doubled.
        let chars = (-length) as usize;
        let byte_len = chars.checked_mul(2).ok_or_else(|| anyhow::anyhow!("fstring length overflow"))?;
        let mut buf = vec![0u8; byte_len.saturating_sub(2)];
        bio.read_exact(&mut buf)?;
        let units: Vec<u16> = buf
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        let s = String::from_utf16(&units)
            .map_err(|e| anyhow::anyhow!("invalid utf-16 fstring: {e}"))?;
        // skip the two-byte null terminator
        let mut term = [0u8; 2];
        bio.read_exact(&mut term)?;
        Ok(s)
    } else if length > 0 {
        let mut buf = vec![0u8; length as usize - 1];
        bio.read_exact(&mut buf)?;
        let s = String::from_utf8(buf).map_err(|e| anyhow::anyhow!("invalid ascii fstring: {e}"))?;
        let mut term = [0u8; 1];
        bio.read_exact(&mut term)?;
        Ok(s)
    } else {
        Ok(String::new())
    }
}

/// Write a length-prefixed f-string to bio.
///
/// Mirrors Python write_fstring. ASCII strings are written with a
/// positive length; non-ASCII strings are UTF-16LE with a negative length.
pub fn write_fstring<W: Write>(bio: &mut W, string: &str) -> Result<()> {
    if string.is_empty() {
        bio.write_all(&0i32.to_le_bytes())?;
        return Ok(());
    }
    if string.is_ascii() {
        let bytes = string.as_bytes();
        bio.write_all(&((bytes.len() as i32 + 1).to_le_bytes()))?;
        bio.write_all(bytes)?;
        bio.write_all(&[0u8])?;
    } else {
        let utf16: Vec<u16> = string.encode_utf16().collect();
        let mut encoded = Vec::with_capacity(utf16.len() * 2);
        for cu in &utf16 {
            encoded.extend_from_slice(&cu.to_le_bytes());
        }
        bio.write_all(&(-((utf16.len() as i32) + 1)).to_le_bytes())?;
        bio.write_all(&encoded)?;
        bio.write_all(&[0u8, 0u8])?;
    }
    Ok(())
}

/// Map a manifest version to its chunk directory name.
///
/// Mirrors Python get_chunk_dir.
pub fn get_chunk_dir(version: u32) -> &'static str {
    if version >= 22 {
        "ChunksV5"
    } else if version >= 15 {
        "ChunksV4"
    } else if version >= 6 {
        "ChunksV3"
    } else if version >= 3 {
        "ChunksV2"
    } else {
        "Chunks"
    }
}

// =======================================================================
// Manifest
// =======================================================================

/// An Epic Games manifest, ported from Python Manifest.
#[derive(Debug, Clone, Default)]
pub struct Manifest {
    pub header_size: u32,
    pub size_compressed: u32,
    pub size_uncompressed: u32,
    pub sha_hash: Vec<u8>,
    pub stored_as: u8,
    pub version: u32,
    pub secret_guid: [u32; 4],
    pub encryption_tag: [u8; 16],
    pub data: Vec<u8>,

    pub meta: ManifestMeta,
    pub chunk_data_list: CDL,
    pub file_manifest_list: FML,
    pub custom_fields: CustomFields,
    pub encrypted_data: Option<EncryptedData>,
}

impl Manifest {
    /// Magic value identifying the format.
    pub const HEADER_MAGIC: u32 = MANIFEST_MAGIC;
    /// Default serialisation version.
    pub const DEFAULT_SERIALISATION_VERSION: u32 = DEFAULT_SERIALISATION_VERSION;

    pub fn new() -> Self {
        Self::default()
    }

    pub fn compressed(&self) -> bool {
        self.stored_as & 0x1 != 0
    }

    pub fn encrypted(&self) -> bool {
        self.stored_as & 0x2 != 0
    }

    /// Decrypt an encrypted manifest in place using secrets.
    ///
    /// Returns true on success (or when not encrypted), false when
    /// the secret is missing. Mirrors Python Manifest.decrypt.
    pub fn decrypt(&mut self, secrets: &HashMap<String, String>) -> bool {
        if !self.encrypted() {
            return true;
        }
        let secret_str: String = self.secret_guid.iter().map(|g| format!("{g:08X}")).collect();
        let secret = match secrets.get(&secret_str) {
            Some(s) => s,
            None => return false,
        };
        let key = match hex::decode(secret) {
            Ok(k) => k,
            Err(_) => return false,
        };
        if key.len() != 16 {
            return false;
        }
        let ed = self.encrypted_data.as_ref().expect("encrypted manifest has encrypted_data");
        let nonce: [u8; 12] = ed.encrypted_header.iv[..12].try_into().expect("iv is 12 bytes");
        let tag = self.encryption_tag;
        let key_arr: [u8; 16] = key.as_slice().try_into().expect("key is 16 bytes");
        let decrypted = match aes_gcm_decrypt(&key_arr, &nonce, &ed.ciphertext, &tag) {
            Ok(d) => d,
            Err(_) => return false,
        };
        let decrypted = if ed.encrypted_header.compressed() {
            match zlib_decompress(&decrypted) {
                Ok(d) => d,
                Err(_) => return false,
            }
        } else {
            decrypted
        };

        let mut bio = std::io::Cursor::new(decrypted);
        self.meta.launch_exe = read_fstring(&mut bio).unwrap_or_default();
        self.meta.launch_command = read_fstring(&mut bio).unwrap_or_default();
        let prereq_count = read_u32(&mut bio).unwrap_or(0);
        self.meta.prereq_ids = (0..prereq_count).filter_map(|_| read_fstring(&mut bio).ok()).collect();
        self.meta.prereq_name = read_fstring(&mut bio).unwrap_or_default();
        self.meta.prereq_path = read_fstring(&mut bio).unwrap_or_default();
        self.meta.prereq_args = read_fstring(&mut bio).unwrap_or_default();
        self.meta.uninstall_action_path = read_fstring(&mut bio).unwrap_or_default();
        self.meta.uninstall_action_args = read_fstring(&mut bio).unwrap_or_default();

        for file in &mut self.file_manifest_list.elements {
            file.filename = read_fstring(&mut bio).unwrap_or_default();
            file.symlink_target = read_fstring(&mut bio).unwrap_or_default();
        }

        self.stored_as ^= 0x2;
        self.secret_guid = [0, 0, 0, 0];
        if let Some(ed) = &mut self.encrypted_data {
            ed.reset();
        }
        true
    }

    /// Read a manifest header + body from data (the raw file bytes).
    ///
    /// Use read_all to also parse the meta/chunk/file/custom-fields
    /// sections after decrypting/decompressing.
    pub fn read(data: &[u8]) -> Result<Self> {
        let mut bio = std::io::Cursor::new(data);
        let magic = read_u32(&mut bio)?;
        if magic != Self::HEADER_MAGIC {
            bail!("No header magic!");
        }

        let mut manifest = Self::new();
        manifest.header_size = read_u32(&mut bio)?;
        manifest.size_uncompressed = read_u32(&mut bio)?;
        manifest.size_compressed = read_u32(&mut bio)?;
        let mut sha = [0u8; 20];
        bio.read_exact(&mut sha)?;
        manifest.sha_hash = sha.to_vec();
        manifest.stored_as = read_u8(&mut bio)?;
        manifest.version = read_u32(&mut bio)?;
        if manifest.version >= 22 {
            manifest.secret_guid = [read_u32(&mut bio)?, read_u32(&mut bio)?, read_u32(&mut bio)?, read_u32(&mut bio)?];
            bio.read_exact(&mut manifest.encryption_tag)?;
        }

        let pos = bio.stream_position()?;
        if pos != manifest.header_size as u64 {
            log::warn!("Did not read entire header {pos} != {}! Header version: {}, please report this on GitHub along with a sample of the problematic manifest!", manifest.header_size, manifest.version);
            let _ = bio.seek(SeekFrom::Start(manifest.header_size as u64));
        }

        let mut body = Vec::new();
        bio.read_to_end(&mut body)?;
        if manifest.compressed() {
            manifest.data = zlib_decompress(&body)?;
            let dec_hash = Sha1::digest(&manifest.data);
            let dec_hex = hex::encode(dec_hash);
            if dec_hex != hex::encode(&manifest.sha_hash) {
                bail!("Hash does not match!");
            }
        } else {
            manifest.data = body;
        }
        Ok(manifest)
    }

    /// Read a full manifest: header, then meta / CDL / FML / custom fields /
    /// encrypted data from the (decompressed) body.
    pub fn read_all(data: &[u8]) -> Result<Self> {
        let mut m = Self::read(data)?;
        let mut tmp = std::io::Cursor::new(m.data.clone());
        m.meta = ManifestMeta::read(&mut tmp)?;
        m.chunk_data_list = CDL::read(&mut tmp, m.meta.feature_level)?;
        m.file_manifest_list = FML::read(&mut tmp)?;
        m.custom_fields = CustomFields::read(&mut tmp)?;
        if m.encrypted() {
            m.encrypted_data = Some(EncryptedData::read(&mut tmp, m.meta.feature_level)?);
        }
        let remaining = (tmp.get_ref().len() as u64).saturating_sub(tmp.position());
        if remaining > 0 {
            log::warn!("Did not read {remaining} remaining bytes in manifest! This may not be a problem.");
        }
        m.data = Vec::new();
        Ok(m)
    }

    /// Serialise the manifest to writer, returning the number of bytes written.
    pub fn write<W: Write + Seek>(&mut self, writer: &mut W, compress: bool) -> Result<u64> {
        let mut body_bio = std::io::Cursor::new(Vec::new());

        // set serialisation version based on enabled features or original version
        let mut target_version = DEFAULT_SERIALISATION_VERSION.max(self.meta.feature_level);
        if self.meta.data_version == 2 {
            target_version = target_version.max(21);
        } else if self.file_manifest_list.version == 2 {
            target_version = target_version.max(20);
        } else if self.file_manifest_list.version == 1 {
            target_version = target_version.max(19);
        } else if self.meta.data_version == 1 {
            target_version = target_version.max(18);
        }

        // Downgrade manifest if unknown newer version
        if target_version > MAX_TARGET_VERSION {
            log::warn!("Trying to serialise an unknown target version: {target_version}, clamping to {MAX_TARGET_VERSION}.");
            target_version = MAX_TARGET_VERSION;
        }

        // Ensure metadata will be correct
        self.meta.feature_level = target_version;

        self.meta.write(&mut body_bio)?;
        self.chunk_data_list.write(&mut body_bio)?;
        self.file_manifest_list.write(&mut body_bio)?;
        self.custom_fields.write(&mut body_bio)?;
        if target_version >= 22 {
            if let Some(ed) = &self.encrypted_data {
                ed.write(&mut body_bio)?;
            }
        }

        self.data = body_bio.into_inner();
        self.size_uncompressed = self.data.len() as u32;
        self.size_compressed = self.size_uncompressed;
        let digest = Sha1::digest(&self.data);
        self.sha_hash = digest.to_vec();

        if self.compressed() || compress {
            self.stored_as |= 0x1;
            self.data = zlib_compress(&self.data)?;
            self.size_compressed = self.data.len() as u32;
        }

        let start = writer.stream_position()?;
        write_u32(writer, Self::HEADER_MAGIC)?;
        write_u32(writer, self.header_size)?;
        write_u32(writer, self.size_uncompressed)?;
        write_u32(writer, self.size_compressed)?;
        writer.write_all(&self.sha_hash)?;
        write_u8(writer, self.stored_as)?;
        write_u32(writer, target_version)?;
        if target_version >= 22 {
            write_u32(writer, self.secret_guid[0])?;
            write_u32(writer, self.secret_guid[1])?;
            write_u32(writer, self.secret_guid[2])?;
            write_u32(writer, self.secret_guid[3])?;
            writer.write_all(&self.encryption_tag)?;
        }
        writer.write_all(&self.data)?;
        let end = writer.stream_position()?;
        Ok(end - start)
    }

    /// Serialise the manifest to an in-memory Vec<u8>.
    pub fn write_to_vec(&mut self, compress: bool) -> Result<Vec<u8>> {
        let mut bio = std::io::Cursor::new(Vec::new());
        self.write(&mut bio, compress)?;
        Ok(bio.into_inner())
    }

    /// Apply a delta manifest on top of this one, mirroring Python apply_delta_manifest.
    pub fn apply_delta_manifest(&mut self, delta_manifest: &Manifest) {
        let mut added = HashSet::new();
        // overwrite file elements with the ones from the delta manifest
        let file_count = self.file_manifest_list.elements.len();
        // get_file_by_path lazily caches the path map (&mut self); Python treats the
        // delta manifest as read-only, so work on a local clone instead of requiring &mut.
        let mut delta_files = delta_manifest.file_manifest_list.clone();
        for idx in 0..file_count {
            let filename = self.file_manifest_list.elements[idx].filename.clone();
            if let Ok(delta_file) = delta_files.get_file_by_path(&filename) {
                self.file_manifest_list.elements[idx] = delta_file.clone();
                added.insert(filename);
            }
        }
        // add other files that may be missing
        for delta_file in &delta_manifest.file_manifest_list.elements {
            if !added.contains(&delta_file.filename) {
                self.file_manifest_list.elements.push(delta_file.clone());
            }
        }
        // update count and clear map
        self.file_manifest_list.count = self.file_manifest_list.elements.len() as u32;
        self.file_manifest_list._path_map = None;

        // ensure guid map exists (0 will most likely yield no result, so ignore ValueError)
        let _ = self.chunk_data_list.get_chunk_by_guid_num(0);

        // add new chunks from delta manifest to main manifest and again clear maps and update count
        let existing_chunk_guids: HashSet<u128> = self.chunk_data_list.elements.iter().map(|c| c.guid_num()).collect();
        for chunk in &delta_manifest.chunk_data_list.elements {
            if !existing_chunk_guids.contains(&chunk.guid_num()) {
                self.chunk_data_list.elements.push(chunk.clone());
            }
        }
        self.chunk_data_list.count = self.chunk_data_list.elements.len() as u32;
        self.chunk_data_list._guid_map = None;
        self.chunk_data_list._guid_int_map = None;
        self.chunk_data_list._path_map = None;
    }
}

// =======================================================================
// ManifestMeta
// =======================================================================

/// Metadata for a manifest, ported from Python ManifestMeta.
#[derive(Debug, Clone, Default)]
pub struct ManifestMeta {
    pub meta_size: u32,
    pub data_version: u8,
    pub feature_level: u32,
    pub is_file_data: bool,
    pub app_id: u32,
    pub app_name: String,
    pub build_version: String,
    pub launch_exe: String,
    pub launch_command: String,
    pub prereq_ids: Vec<String>,
    pub prereq_name: String,
    pub prereq_path: String,
    pub prereq_args: String,
    pub uninstall_action_path: String,
    pub uninstall_action_args: String,
    /// Lazy build id (mirrors Python's _build_id property cache).
    _build_id: Option<String>,
}

impl ManifestMeta {
    pub fn new() -> Self {
        Self::default()
    }

    /// base64(sha1(app_id + app_name + build_version + launch_exe + launch_command)),
    /// URL-safe, no padding.
    pub fn build_id(&mut self) -> &str {
        if self._build_id.is_some() {
            return self._build_id.as_deref().unwrap();
        }
        let mut s = Sha1::new();
        s.update(&self.app_id.to_le_bytes());
        s.update(self.app_name.as_bytes());
        s.update(self.build_version.as_bytes());
        s.update(self.launch_exe.as_bytes());
        s.update(self.launch_command.as_bytes());
        let digest = s.finalize();
        let encoded = base64_urlsafe_nopad(&digest);
        self._build_id = Some(encoded);
        self._build_id.as_deref().unwrap()
    }

    pub fn read(bio: &mut (impl Read + Seek)) -> Result<Self> {
        let mut meta = Self::new();
        meta.meta_size = read_u32(bio)?;
        meta.data_version = read_u8(bio)?;
        meta.feature_level = read_u32(bio)?;
        meta.is_file_data = read_u8(bio)? == 1;
        meta.app_id = read_u32(bio)?;
        meta.app_name = read_fstring(bio)?;
        meta.build_version = read_fstring(bio)?;
        meta.launch_exe = read_fstring(bio)?;
        meta.launch_command = read_fstring(bio)?;

        let entries = read_u32(bio)?;
        for _ in 0..entries {
            meta.prereq_ids.push(read_fstring(bio)?);
        }
        meta.prereq_name = read_fstring(bio)?;
        meta.prereq_path = read_fstring(bio)?;
        meta.prereq_args = read_fstring(bio)?;

        // Manifest version 18 with data version >= 1 stores build ID
        if meta.data_version >= 1 {
            meta._build_id = Some(read_fstring(bio)?);
        }
        // Manifest version 21 with data version >= 2 stores uninstall commands
        if meta.data_version >= 2 {
            meta.uninstall_action_path = read_fstring(bio)?;
            meta.uninstall_action_args = read_fstring(bio)?;
        }

        let size_read = bio.stream_position()?;
        if size_read != meta.meta_size as u64 {
            log::warn!("Did not read entire manifest metadata! Version: {}, {} bytes missing, skipping...", meta.data_version, meta.meta_size - size_read as u32);
            let _ = bio.seek(SeekFrom::Current((meta.meta_size as i64 - size_read as i64)));
            meta.data_version = 0;
        }
        Ok(meta)
    }

    pub fn write(&mut self, bio: &mut (impl Write + Seek)) -> Result<()> {
        let meta_start = bio.stream_position()?;
        write_u32(bio, 0)?; // placeholder size
        write_u8(bio, self.data_version)?;
        write_u32(bio, self.feature_level)?;
        write_u8(bio, self.is_file_data as u8)?;
        write_u32(bio, self.app_id)?;
        write_fstring(bio, &self.app_name)?;
        write_fstring(bio, &self.build_version)?;
        write_fstring(bio, &self.launch_exe)?;
        write_fstring(bio, &self.launch_command)?;

        write_u32(bio, self.prereq_ids.len() as u32)?;
        for preqre_id in &self.prereq_ids {
            write_fstring(bio, preqre_id)?;
        }

        write_fstring(bio, &self.prereq_name)?;
        write_fstring(bio, &self.prereq_path)?;
        write_fstring(bio, &self.prereq_args)?;

        if self.data_version >= 1 {
            let build_id = self.build_id();
            write_fstring(bio, build_id)?;
        }
        if self.data_version >= 2 {
            write_fstring(bio, &self.uninstall_action_path)?;
            write_fstring(bio, &self.uninstall_action_args)?;
        }

        let meta_end = bio.stream_position()?;
        bio.seek(SeekFrom::Start(meta_start))?;
        write_u32(bio, (meta_end - meta_start) as u32)?;
        bio.seek(SeekFrom::Start(meta_end))?;
        Ok(())
    }
}

// =======================================================================
// CDL (Chunk Data List)
// =======================================================================

/// The chunk data list section of a manifest.
#[derive(Debug, Clone, Default)]
pub struct CDL {
    pub version: u8,
    pub size: u32,
    pub count: u32,
    pub elements: Vec<ChunkInfo>,
    _manifest_version: u32,
    _guid_map: Option<HashMap<String, usize>>,
    _guid_int_map: Option<HashMap<u128, usize>>,
    _path_map: Option<HashMap<String, usize>>,
}

impl CDL {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn get_chunk_by_path(&mut self, path: &str) -> Result<&ChunkInfo> {
        if self._path_map.is_none() {
            let mut map = HashMap::new();
            for (index, chunk) in self.elements.iter().enumerate() {
                map.insert(chunk.path(), index);
            }
            self._path_map = Some(map);
        }
        let index = self._path_map.as_ref().unwrap().get(path).copied();
        match index {
            Some(i) => Ok(&self.elements[i]),
            None => bail!("Invalid path! {path}"),
        }
    }

    pub fn get_chunk_by_guid(&mut self, guid: &str) -> Result<&ChunkInfo> {
        self.get_chunk_by_guid_str(guid)
    }

    pub fn get_chunk_by_guid_num(&mut self, guid_int: u128) -> Result<&ChunkInfo> {
        if self._guid_int_map.is_none() {
            let mut map = HashMap::new();
            for (index, chunk) in self.elements.iter().enumerate() {
                map.insert(chunk.guid_num(), index);
            }
            self._guid_int_map = Some(map);
        }
        let index = self._guid_int_map.as_ref().unwrap().get(&guid_int).copied();
        match index {
            Some(i) => Ok(&self.elements[i]),
            None => bail!("Invalid GUID! {:x}", guid_int),
        }
    }

    fn get_chunk_by_guid_str(&mut self, guid: &str) -> Result<&ChunkInfo> {
        if self._guid_map.is_none() {
            let mut map = HashMap::new();
            for (index, chunk) in self.elements.iter().enumerate() {
                map.insert(chunk.guid_str(), index);
            }
            self._guid_map = Some(map);
        }
        let index = self._guid_map.as_ref().unwrap().get(&guid.to_lowercase()).copied();
        match index {
            Some(i) => Ok(&self.elements[i]),
            None => bail!("Invalid GUID! {guid}"),
        }
    }

    pub fn read(bio: &mut (impl Read + Seek), manifest_version: u32) -> Result<Self> {
        let cdl_start = bio.stream_position()?;
        let mut cdl = Self::new();
        cdl._manifest_version = manifest_version;

        cdl.size = read_u32(bio)?;
        cdl.version = read_u8(bio)?;
        cdl.count = read_u32(bio)?;

        for _ in 0..cdl.count {
            cdl.elements.push(ChunkInfo::new(manifest_version));
        }

        for chunk in &mut cdl.elements {
            chunk.guid = [read_u32(bio)?, read_u32(bio)?, read_u32(bio)?, read_u32(bio)?];
        }
        for chunk in &mut cdl.elements {
            chunk.hash = read_u64(bio)?;
        }
        for chunk in &mut cdl.elements {
            let mut sha = [0u8; 20];
            bio.read_exact(&mut sha)?;
            chunk.sha_hash = sha;
        }
        for chunk in &mut cdl.elements {
            chunk.set_group_num(read_u8(bio)?);
        }
        for chunk in &mut cdl.elements {
            chunk.window_size = read_u32(bio)?;
        }
        for chunk in &mut cdl.elements {
            chunk.file_size = read_i64(bio)?;
        }

        if manifest_version >= 22 {
            for chunk in &mut cdl.elements {
                chunk.secret_guid = Some([read_u32(bio)?, read_u32(bio)?, read_u32(bio)?, read_u32(bio)?]);
            }
            for chunk in &mut cdl.elements {
                chunk.window_size_compressed = read_u32(bio)?;
            }
            for chunk in &mut cdl.elements {
                let mut tag = [0u8; 16];
                bio.read_exact(&mut tag)?;
                chunk.encryption_tag = tag;
            }
        }

        let size_read = bio.stream_position()? - cdl_start;
        if size_read != cdl.size as u64 {
            log::warn!("Did not read entire chunk data list! Version: {}, {} bytes missing, skipping...", cdl.version, cdl.size - size_read as u32);
            let _ = bio.seek(SeekFrom::Current((cdl.size as i64 - size_read as i64)));
            cdl.version = 0;
        }
        Ok(cdl)
    }

    pub fn write(&self, bio: &mut (impl Write + Seek)) -> Result<()> {
        let cdl_start = bio.stream_position()?;
        write_u32(bio, 0)?; // placeholder size
        write_u8(bio, self.version)?;
        write_u32(bio, self.elements.len() as u32)?;

        for chunk in &self.elements {
            write_u32(bio, chunk.guid[0])?;
            write_u32(bio, chunk.guid[1])?;
            write_u32(bio, chunk.guid[2])?;
            write_u32(bio, chunk.guid[3])?;
        }
        for chunk in &self.elements {
            write_u64(bio, chunk.hash)?;
        }
        for chunk in &self.elements {
            bio.write_all(&chunk.sha_hash)?;
        }
        for chunk in &self.elements {
            write_u8(bio, chunk.group_num())?;
        }
        for chunk in &self.elements {
            write_u32(bio, chunk.window_size)?;
        }
        for chunk in &self.elements {
            write_i64(bio, chunk.file_size)?;
        }

        if self._manifest_version >= 22 {
            for chunk in &self.elements {
                let sg = chunk.secret_guid.unwrap_or([0, 0, 0, 0]);
                write_u32(bio, sg[0])?;
                write_u32(bio, sg[1])?;
                write_u32(bio, sg[2])?;
                write_u32(bio, sg[3])?;
            }
            for chunk in &self.elements {
                write_u32(bio, chunk.window_size_compressed)?;
            }
            for chunk in &self.elements {
                bio.write_all(&chunk.encryption_tag)?;
            }
        }

        let cdl_end = bio.stream_position()?;
        bio.seek(SeekFrom::Start(cdl_start))?;
        write_u32(bio, (cdl_end - cdl_start) as u32)?;
        bio.seek(SeekFrom::Start(cdl_end))?;
        Ok(())
    }
}

// =======================================================================
// ChunkInfo
// =======================================================================

/// One entry in a CDL, ported from Python ChunkInfo.
#[derive(Debug, Clone, Default)]
pub struct ChunkInfo {
    pub guid: [u32; 4],
    pub hash: u64,
    pub sha_hash: [u8; 20],
    pub window_size: u32,
    pub file_size: i64,
    pub secret_guid: Option<[u32; 4]>,
    pub window_size_compressed: u32,
    pub encryption_tag: [u8; 16],
    _manifest_version: u32,
    _group_num: Option<u8>,
    _guid_str: Option<String>,
    _guid_num: Option<u128>,
}

impl ChunkInfo {
    pub fn new(manifest_version: u32) -> Self {
        Self {
            _manifest_version: manifest_version,
            ..Default::default()
        }
    }

    pub fn guid_str(&self) -> String {
        self._guid_str.clone().unwrap_or_else(|| {
            self.guid.iter().map(|g| format!("{g:08x}")).collect::<Vec<_>>().join("-")
        })
    }

    pub fn guid_num(&self) -> u128 {
        self._guid_num.unwrap_or_else(|| {
            (self.guid[3] as u128) | ((self.guid[2] as u128) << 32) | ((self.guid[1] as u128) << 64) | ((self.guid[0] as u128) << 96)
        })
    }

    pub fn group_num(&self) -> u8 {
        if self._group_num.is_some() {
            return self._group_num.unwrap();
        }
        let bytes: Vec<u8> = self.guid.iter().flat_map(|g| g.to_le_bytes()).collect();
        let crc = crc32_of(&bytes);
        (crc % 100) as u8
    }

    pub fn set_group_num(&mut self, value: u8) {
        self._group_num = Some(value);
    }

    /// The chunk download path, mirroring Python's path property.
    pub fn path(&self) -> String {
        if self._manifest_version >= 22 {
            let guid_invalid = self.secret_guid.is_none() || self.secret_guid == Some([0, 0, 0, 0]);
            let sg = self.secret_guid.unwrap_or([0, 0, 0, 0]);
            let secret_bytes: Vec<u8> = sg.iter().flat_map(|g| g.to_le_bytes()).collect();
            let secret_b64 = base64_urlsafe_nopad(&secret_bytes);
            let secret_part = if guid_invalid { "plain".to_string() } else { secret_b64 };
            let hash_bytes = self.hash.to_le_bytes();
            let hash_b64 = base64_urlsafe_nopad(&hash_bytes);
            let guid_bytes: Vec<u8> = self.guid.iter().flat_map(|g| g.to_le_bytes()).collect();
            let guid_b64 = base64_urlsafe_nopad(&guid_bytes);
            format!("{}/{secret_part}/{:02}/{hash_b64}_{guid_b64}.chunk", get_chunk_dir(self._manifest_version), self.group_num())
        } else {
            let guid_upper: String = self.guid.iter().map(|g| format!("{g:08X}")).collect();
            format!("{}/{:02}/{:016X}_{}.chunk", get_chunk_dir(self._manifest_version), self.group_num(), self.hash, guid_upper)
        }
    }
}

// =======================================================================
// FML (File Manifest List)
// =======================================================================

/// The file manifest list section of a manifest.
#[derive(Debug, Clone, Default)]
pub struct FML {
    pub version: u8,
    pub size: u32,
    pub count: u32,
    pub elements: Vec<FileManifest>,
    _path_map: Option<HashMap<String, usize>>,
}

impl FML {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn get_file_by_path(&mut self, path: &str) -> Result<&FileManifest> {
        if self._path_map.is_none() {
            let mut map = HashMap::new();
            for (index, fm) in self.elements.iter().enumerate() {
                map.insert(fm.filename.clone(), index);
            }
            self._path_map = Some(map);
        }
        let index = self._path_map.as_ref().unwrap().get(path).copied();
        match index {
            Some(i) => Ok(&self.elements[i]),
            None => bail!("Invalid path! {path}"),
        }
    }

    pub fn read(bio: &mut (impl Read + Seek)) -> Result<Self> {
        let fml_start = bio.stream_position()?;
        let mut fml = Self::new();
        fml.size = read_u32(bio)?;
        fml.version = read_u8(bio)?;
        fml.count = read_u32(bio)?;

        for _ in 0..fml.count {
            fml.elements.push(FileManifest::new());
        }
        for fm in &mut fml.elements {
            fm.filename = read_fstring(bio)?;
        }
        for fm in &mut fml.elements {
            fm.symlink_target = read_fstring(bio)?;
        }
        for fm in &mut fml.elements {
            let mut hash = [0u8; 20];
            bio.read_exact(&mut hash)?;
            fm.hash = hash.to_vec();
        }
        for fm in &mut fml.elements {
            fm.flags = read_u8(bio)?;
        }
        for fm in &mut fml.elements {
            let elem = read_u32(bio)?;
            for _ in 0..elem {
                fm.install_tags.push(read_fstring(bio)?);
            }
        }
        for fm in &mut fml.elements {
            let elem = read_u32(bio)?;
            let mut offset = 0u32;
            for _ in 0..elem {
                let start = bio.stream_position()?;
                let _size = read_u32(bio)?;
                let mut guid = [0u32; 4];
                for g in &mut guid { *g = read_u32(bio)?; }
                let cpoffset = read_u32(bio)?;
                let cpsize = read_u32(bio)?;
                fm.chunk_parts.push(ChunkPart { guid, offset: cpoffset, size: cpsize, file_offset: offset, _guid_str: None, _guid_num: None });
                offset += cpsize;
                let diff = (bio.stream_position()? - start) - _size as u64;
                if diff > 0 {
                    log::warn!("Did not read {diff} bytes from chunk part!");
                    let _ = bio.seek(SeekFrom::Current(diff as i64));
                }
            }
        }
        // MD5 hash + MIME type (Manifest feature level 19)
        if fml.version >= 1 {
            for fm in &mut fml.elements {
                let has_md5 = read_u32(bio)?;
                if has_md5 != 0 {
                    let mut md5 = [0u8; 16];
                    bio.read_exact(&mut md5)?;
                    fm.hash_md5 = md5.to_vec();
                }
            }
            for fm in &mut fml.elements {
                fm.mime_type = read_fstring(bio)?;
            }
        }
        // SHA256 hash (Manifest feature level 20)
        if fml.version >= 2 {
            for fm in &mut fml.elements {
                let mut sha256 = [0u8; 32];
                bio.read_exact(&mut sha256)?;
                fm.hash_sha256 = sha256.to_vec();
            }
        }
        // we have to calculate the actual file size ourselves
        for fm in &mut fml.elements {
            fm.file_size = fm.chunk_parts.iter().map(|c| c.size as u64).sum();
        }

        let size_read = bio.stream_position()? - fml_start;
        if size_read != fml.size as u64 {
            log::warn!("Did not read entire file data list! Version: {}, {} bytes missing, skipping...", fml.version, fml.size - size_read as u32);
            let _ = bio.seek(SeekFrom::Current((fml.size as i64 - size_read as i64)));
            fml.version = 0;
        }
        Ok(fml)
    }

    pub fn write(&self, bio: &mut (impl Write + Seek)) -> Result<()> {
        let fml_start = bio.stream_position()?;
        write_u32(bio, 0)?; // placeholder size
        write_u8(bio, self.version)?;
        write_u32(bio, self.elements.len() as u32)?;

        for fm in &self.elements {
            write_fstring(bio, &fm.filename)?;
        }
        for fm in &self.elements {
            write_fstring(bio, &fm.symlink_target)?;
        }
        for fm in &self.elements {
            bio.write_all(&fm.hash)?;
        }
        for fm in &self.elements {
            write_u8(bio, fm.flags)?;
        }
        for fm in &self.elements {
            write_u32(bio, fm.install_tags.len() as u32)?;
            for tag in &fm.install_tags {
                write_fstring(bio, tag)?;
            }
        }
        // finally, write the chunk parts
        for fm in &self.elements {
            write_u32(bio, fm.chunk_parts.len() as u32)?;
            for cp in &fm.chunk_parts {
                // size is always 28 bytes (4 size + 16 guid + 4 offset + 4 size)
                write_u32(bio, 28)?;
                write_u32(bio, cp.guid[0])?;
                write_u32(bio, cp.guid[1])?;
                write_u32(bio, cp.guid[2])?;
                write_u32(bio, cp.guid[3])?;
                write_u32(bio, cp.offset)?;
                write_u32(bio, cp.size)?;
            }
        }
        if self.version >= 1 {
            for fm in &self.elements {
                let has_md5 = if fm.hash_md5.is_empty() { 0 } else { 1 };
                write_u32(bio, has_md5)?;
                if has_md5 != 0 {
                    bio.write_all(&fm.hash_md5)?;
                }
            }
            for fm in &self.elements {
                write_fstring(bio, &fm.mime_type)?;
            }
        }
        if self.version >= 2 {
            for fm in &self.elements {
                bio.write_all(&fm.hash_sha256)?;
            }
        }
        let fml_end = bio.stream_position()?;
        bio.seek(SeekFrom::Start(fml_start))?;
        write_u32(bio, (fml_end - fml_start) as u32)?;
        bio.seek(SeekFrom::Start(fml_end))?;
        Ok(())
    }
}

// =======================================================================
// FileManifest
// =======================================================================

/// One entry in an FML, ported from Python FileManifest.
#[derive(Debug, Clone, Default)]
pub struct FileManifest {
    pub filename: String,
    pub symlink_target: String,
    pub hash: Vec<u8>,
    pub flags: u8,
    pub install_tags: Vec<String>,
    pub chunk_parts: Vec<ChunkPart>,
    pub file_size: u64,
    pub hash_md5: Vec<u8>,
    pub mime_type: String,
    pub hash_sha256: Vec<u8>,
}

impl FileManifest {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn read_only(&self) -> bool {
        self.flags & 0x1 != 0
    }

    pub fn compressed(&self) -> bool {
        self.flags & 0x2 != 0
    }

    pub fn executable(&self) -> bool {
        self.flags & 0x4 != 0
    }

    /// SHA1 hash alias (Python: sha_hash returns self.hash).
    pub fn sha_hash(&self) -> &[u8] {
        &self.hash
    }
}

// =======================================================================
// ChunkPart
// =======================================================================

/// One chunk part of a FileManifest, ported from Python ChunkPart.
#[derive(Debug, Clone)]
pub struct ChunkPart {
    pub guid: [u32; 4],
    pub offset: u32,
    pub size: u32,
    pub file_offset: u32,
    _guid_str: Option<String>,
    _guid_num: Option<u128>,
}

impl ChunkPart {
    /// Construct with empty lazy-cache slots (mirrors Python's __init__ defaults).
    pub fn new(guid: [u32; 4], offset: u32, size: u32, file_offset: u32) -> Self {
        Self {
            guid,
            offset,
            size,
            file_offset,
            _guid_str: None,
            _guid_num: None,
        }
    }

    pub fn guid_str(&self) -> String {
        self._guid_str.clone().unwrap_or_else(|| {
            self.guid.iter().map(|g| format!("{g:08x}")).collect::<Vec<_>>().join("-")
        })
    }

    pub fn guid_num(&self) -> u128 {
        self._guid_num.unwrap_or_else(|| {
            (self.guid[3] as u128) | ((self.guid[2] as u128) << 32) | ((self.guid[1] as u128) << 64) | ((self.guid[0] as u128) << 96)
        })
    }
}

// =======================================================================
// CustomFields
// =======================================================================

/// The custom fields section of a manifest (ordered key/value list).
#[derive(Debug, Clone, Default)]
pub struct CustomFields {
    pub size: u32,
    pub version: u8,
    pub count: u32,
    entries: Vec<(String, String)>,
}

impl CustomFields {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn get(&self, item: &str) -> Option<&str> {
        self.entries.iter().find(|(k, _)| k == item).map(|(_, v)| v.as_str())
    }

    pub fn set(&mut self, key: String, value: String) {
        if let Some(entry) = self.entries.iter_mut().find(|(k, _)| k == &key) {
            entry.1 = value;
        } else {
            self.entries.push((key, value));
        }
    }

    pub fn keys(&self) -> impl Iterator<Item = &String> {
        self.entries.iter().map(|(k, _)| k)
    }

    pub fn values(&self) -> impl Iterator<Item = &String> {
        self.entries.iter().map(|(_, v)| v)
    }

    pub fn items(&self) -> impl Iterator<Item = &(String, String)> {
        self.entries.iter()
    }

    /// Pythonic m[item] accessor (returns None when missing).
    pub fn index(&self, item: &str) -> Option<&str> {
        self.get(item)
    }

    pub fn read(bio: &mut (impl Read + Seek)) -> Result<Self> {
        let mut cf = Self::new();
        let cf_start = bio.stream_position()?;
        cf.size = read_u32(bio)?;
        cf.version = read_u8(bio)?;
        cf.count = read_u32(bio)?;
        let mut keys = Vec::new();
        let mut values = Vec::new();
        for _ in 0..cf.count {
            keys.push(read_fstring(bio)?);
        }
        for _ in 0..cf.count {
            values.push(read_fstring(bio)?);
        }
        cf.entries = keys.into_iter().zip(values.into_iter()).collect();

        let size_read = bio.stream_position()? - cf_start;
        if size_read != cf.size as u64 {
            log::warn!("Did not read entire custom fields part! Version: {}, {} bytes missing, skipping...", cf.version, cf.size - size_read as u32);
            let _ = bio.seek(SeekFrom::Current((cf.size as i64 - size_read as i64)));
            cf.version = 0;
        }
        Ok(cf)
    }

    pub fn write(&self, bio: &mut (impl Write + Seek)) -> Result<()> {
        let cf_start = bio.stream_position()?;
        write_u32(bio, 0)?; // placeholder size
        write_u8(bio, self.version)?;
        write_u32(bio, self.entries.len() as u32)?;
        for key in self.keys() {
            write_fstring(bio, key)?;
        }
        for value in self.values() {
            write_fstring(bio, value)?;
        }
        let cf_end = bio.stream_position()?;
        bio.seek(SeekFrom::Start(cf_start))?;
        write_u32(bio, (cf_end - cf_start) as u32)?;
        bio.seek(SeekFrom::Start(cf_end))?;
        Ok(())
    }
}

// =======================================================================
// EncryptedData / EncryptedDataHeader
// =======================================================================

/// Encrypted data section (Manifest feature level 24+).
#[derive(Debug, Clone)]
pub struct EncryptedData {
    pub size: u32,
    pub version: u8,
    pub encrypted_header: EncryptedDataHeader,
    pub ciphertext: Vec<u8>,
}

impl EncryptedData {
    pub fn new() -> Self {
        Self {
            size: 0,
            version: 0,
            encrypted_header: EncryptedDataHeader::new(),
            ciphertext: Vec::new(),
        }
    }

    pub fn reset(&mut self) {
        self.size = 0;
        self.version = 0;
        self.ciphertext.clear();
        self.encrypted_header = EncryptedDataHeader::new();
    }

    pub fn read(bio: &mut (impl Read + Seek), feature_level: u32) -> Result<Self> {
        let mut ed = Self::new();
        if feature_level < 24 {
            return Ok(ed);
        }
        let ed_start = bio.stream_position()?;
        ed.size = read_u32(bio)?;
        ed.version = read_u8(bio)?;
        let cipher_size = read_u32(bio)?;
        let mut cipher_bytes = vec![0u8; cipher_size as usize];
        bio.read_exact(&mut cipher_bytes)?;
        let mut data = std::io::Cursor::new(cipher_bytes);
        ed.encrypted_header = EncryptedDataHeader::read(&mut data)?;
        let ciphertext_size = read_u32(&mut data)?;
        let mut ciphertext = vec![0u8; ciphertext_size as usize];
        data.read_exact(&mut ciphertext)?;
        ed.ciphertext = ciphertext;

        let size_read = bio.stream_position()? - ed_start;
        if size_read != ed.size as u64 {
            log::warn!("Did not read entire encrypted data part! Version: {}, {} bytes missing, skipping...", ed.version, ed.size - size_read as u32);
            let _ = bio.seek(SeekFrom::Current((ed.size as i64 - size_read as i64)));
            ed.version = 0;
        }
        Ok(ed)
    }

    pub fn write(&self, bio: &mut (impl Write + Seek)) -> Result<()> {
        let ed_start = bio.stream_position()?;
        write_u32(bio, 0)?; // placeholder size
        write_u8(bio, self.version)?;
        let cipher_start = bio.stream_position()?;
        write_u32(bio, 0)?; // cipher size placeholder
        self.encrypted_header.write(bio)?;
        write_u32(bio, self.ciphertext.len() as u32)?;
        bio.write_all(&self.ciphertext)?;
        let ed_end = bio.stream_position()?;
        bio.seek(SeekFrom::Start(cipher_start))?;
        write_u32(bio, (ed_end - cipher_start) as u32)?;
        bio.seek(SeekFrom::Start(ed_start))?;
        write_u32(bio, (ed_end - ed_start) as u32)?;
        bio.seek(SeekFrom::Start(ed_end))?;
        Ok(())
    }
}

/// Header of the encrypted data section.
#[derive(Debug, Clone)]
pub struct EncryptedDataHeader {
    pub size: u32,
    pub version: u32,
    pub stored_as: u8,
    pub data_uncompressed: u32,
    pub data_compressed: u32,
    pub iv: Vec<u8>,
}

impl EncryptedDataHeader {
    pub fn new() -> Self {
        Self {
            size: 0,
            version: 0,
            stored_as: 0,
            data_uncompressed: 0,
            data_compressed: 0,
            iv: Vec::new(),
        }
    }

    pub fn compressed(&self) -> bool {
        self.stored_as & 0x1 != 0
    }

    pub fn read(bio: &mut (impl Read + Seek)) -> Result<Self> {
        let mut edh = Self::new();
        let edh_start = bio.stream_position()?;
        edh.size = read_u32(bio)?;
        edh.version = read_u32(bio)?;
        edh.stored_as = read_u8(bio)?;
        edh.data_uncompressed = read_u32(bio)?;
        edh.data_compressed = read_u32(bio)?;
        let iv_len = read_u32(bio)?;
        let mut iv = vec![0u8; iv_len as usize];
        bio.read_exact(&mut iv)?;
        edh.iv = iv;
        let size_read = bio.stream_position()? - edh_start;
        if size_read != edh.size as u64 {
            log::warn!("Did not read entire encrypted header data part! Version: {}, {} bytes missing, skipping...", edh.version, edh.size - size_read as u32);
            let _ = bio.seek(SeekFrom::Current((edh.size as i64 - size_read as i64)));
            edh.version = 0;
        }
        Ok(edh)
    }

    pub fn write(&self, bio: &mut (impl Write + Seek)) -> Result<()> {
        let edh_start = bio.stream_position()?;
        write_u32(bio, 0)?;
        write_u32(bio, self.version)?;
        write_u8(bio, self.stored_as)?;
        write_u32(bio, self.data_uncompressed)?;
        write_u32(bio, self.data_compressed)?;
        write_u32(bio, self.iv.len() as u32)?;
        bio.write_all(&self.iv)?;
        let end = bio.stream_position()?;
        bio.seek(SeekFrom::Start(edh_start))?;
        write_u32(bio, (end - edh_start) as u32)?;
        bio.seek(SeekFrom::Start(end))?;
        Ok(())
    }
}

// =======================================================================
// ManifestComparison
// =======================================================================

/// Result of comparing two manifests, ported from Python ManifestComparison.
#[derive(Debug, Clone, Default)]
pub struct ManifestComparison {
    pub added: HashSet<String>,
    pub removed: HashSet<String>,
    pub changed: HashSet<String>,
    pub unchanged: HashSet<String>,
}

impl ManifestComparison {
    pub fn create(manifest: &Manifest, old_manifest: Option<&Manifest>) -> Self {
        let mut comp = Self::default();
        let Some(old_manifest) = old_manifest else {
            comp.added = manifest.file_manifest_list.elements.iter().map(|fm| fm.filename.clone()).collect();
            return comp;
        };
        let mut old_files: HashMap<String, Vec<u8>> = HashMap::new();
        for fm in &old_manifest.file_manifest_list.elements {
            old_files.insert(fm.filename.clone(), fm.hash.clone());
        }
        for fm in &manifest.file_manifest_list.elements {
            if let Some(old_hash) = old_files.remove(&fm.filename) {
                if fm.hash == old_hash {
                    comp.unchanged.insert(fm.filename.clone());
                } else {
                    comp.changed.insert(fm.filename.clone());
                }
            } else {
                comp.added.insert(fm.filename.clone());
            }
        }
        if !old_files.is_empty() {
            comp.removed = old_files.into_keys().collect();
        }
        comp
    }
}

// =======================================================================
// Internal helpers
// =======================================================================

fn read_u8<R: Read>(r: &mut R) -> Result<u8> {
    let mut b = [0u8; 1];
    r.read_exact(&mut b)?;
    Ok(b[0])
}

fn read_u32<R: Read>(r: &mut R) -> Result<u32> {
    let mut b = [0u8; 4];
    r.read_exact(&mut b)?;
    Ok(u32::from_le_bytes(b))
}

fn read_u64<R: Read>(r: &mut R) -> Result<u64> {
    let mut b = [0u8; 8];
    r.read_exact(&mut b)?;
    Ok(u64::from_le_bytes(b))
}

fn read_i64<R: Read>(r: &mut R) -> Result<i64> {
    let mut b = [0u8; 8];
    r.read_exact(&mut b)?;
    Ok(i64::from_le_bytes(b))
}

fn write_u8<W: Write>(w: &mut W, v: u8) -> Result<()> {
    w.write_all(&[v])?;
    Ok(())
}

fn write_u32<W: Write>(w: &mut W, v: u32) -> Result<()> {
    w.write_all(&v.to_le_bytes())?;
    Ok(())
}

fn write_u64<W: Write>(w: &mut W, v: u64) -> Result<()> {
    w.write_all(&v.to_le_bytes())?;
    Ok(())
}

fn write_i64<W: Write>(w: &mut W, v: i64) -> Result<()> {
    w.write_all(&v.to_le_bytes())?;
    Ok(())
}

/// CRC-32 (IEEE) used by ChunkInfo::group_num.
fn crc32_of(data: &[u8]) -> u32 {
    let mut crc: u32 = 0xFFFF_FFFF;
    for &byte in data {
        crc ^= byte as u32;
        for _ in 0..8 {
            if crc & 1 != 0 {
                crc = (crc >> 1) ^ 0xED_B8_83_20;
            } else {
                crc >>= 1;
            }
        }
    }
    !crc
}

/// Base64 URL-safe encoding with no padding.
fn base64_urlsafe_nopad(bytes: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

/// zlib-compress input (default level 6).
fn zlib_compress(input: &[u8]) -> Result<Vec<u8>> {
    let mut enc = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
    enc.write_all(input)?;
    enc.finish().map_err(|e| anyhow::anyhow!("zlib compress: {e}"))
}

/// zlib-decompress input.
fn zlib_decompress(input: &[u8]) -> Result<Vec<u8>> {
    let mut dec = flate2::read::ZlibDecoder::new(input);
    let mut out = Vec::new();
    dec.read_to_end(&mut out)?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn fstring_ascii_round_trip() {
        let mut bio = std::io::Cursor::new(Vec::new());
        write_fstring(&mut bio, "hello").unwrap();
        write_fstring(&mut bio, "").unwrap();
        let bytes = bio.into_inner();
        let mut bio = std::io::Cursor::new(bytes);
        assert_eq!(read_fstring(&mut bio).unwrap(), "hello");
        assert_eq!(read_fstring(&mut bio).unwrap(), "");
    }

    #[test]
    fn fstring_utf16_round_trip() {
        let mut bio = std::io::Cursor::new(Vec::new());
        write_fstring(&mut bio, "h\u{e9}llo").unwrap();
        let bytes = bio.into_inner();
        let mut bio = std::io::Cursor::new(bytes);
        assert_eq!(read_fstring(&mut bio).unwrap(), "h\u{e9}llo");
    }

    #[test]
    fn manifest_meta_build_id() {
        let mut meta = ManifestMeta::new();
        meta.app_id = 1234;
        meta.app_name = "TestApp".to_string();
        meta.build_version = "1.0.0".to_string();
        meta.launch_exe = "Game.exe".to_string();
        meta.launch_command = "".to_string();
        let id = meta.build_id();
        assert!(!id.is_empty());
        assert!(id.as_bytes().iter().all(|b| *b != b"+"[0] && *b != b"/"[0] && *b != b"="[0]));
    }

    #[test]
    fn custom_fields_ordered_round_trip() {
        let mut cf = CustomFields::new();
        cf.set("CloudSaveFolder".to_string(), "/saves".to_string());
        cf.set("Foo".to_string(), "bar".to_string());
        assert_eq!(cf.get("CloudSaveFolder"), Some("/saves"));
        assert_eq!(cf.get("Foo"), Some("bar"));
        cf.set("Foo".to_string(), "baz".to_string());
        assert_eq!(cf.get("Foo"), Some("baz"));
        assert_eq!(cf.entries.len(), 2);
        let mut bio = std::io::Cursor::new(Vec::new());
        cf.write(&mut bio).unwrap();
        let bytes = bio.into_inner();
        let mut bio = std::io::Cursor::new(bytes);
        let back = CustomFields::read(&mut bio).unwrap();
        assert_eq!(back.get("CloudSaveFolder"), Some("/saves"));
        assert_eq!(back.get("Foo"), Some("baz"));
    }

    #[test]
    fn chunk_info_path_v22() {
        let mut ci = ChunkInfo::new(22);
        ci.guid = [0x11223344, 0x55667788, 0x99AABBCC, 0xDDEEFF00];
        ci.hash = 0xDEADBEEFCAFEF00D;
        let p = ci.path();
        assert!(p.starts_with("ChunksV5/plain/"));
        assert!(p.ends_with(".chunk"));
    }

    #[test]
    fn manifest_comparison_create() {
        let mut m = Manifest::new();
        m.file_manifest_list.elements.push(FileManifest { filename: "a.txt".to_string(), ..Default::default() });
        m.file_manifest_list.elements.push(FileManifest { filename: "b.txt".to_string(), ..Default::default() });
        let comp = ManifestComparison::create(&m, None);
        assert!(comp.added.contains("a.txt"));
        assert!(comp.added.contains("b.txt"));
        assert!(comp.removed.is_empty());
    }
}


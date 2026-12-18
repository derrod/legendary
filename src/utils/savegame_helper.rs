//! Save-game packaging helper, ported from legendary/utils/savegame_helper.py.
//!
//! [SaveGameHelper] walks a folder of save files, splits them into 1 MiB
//! chunks, builds an Epic binary manifest and returns the temporary files
//! ready for upload.
//!
//! Deviations from the Python reference:
//! * `files` is a `HashMap<String, NamedTempFile>\) (Python stores the open
//!   temporary file objects); callers borrow the returned handles.
//! * Logging uses the `log\) crate macros instead of a stored `Logger\).
//! * `fnmatch\) is backed by the `wildmatch\) crate (case-sensitive by default).
//!
//! Byte-compatibility: the manifest written by [`package_savegame\)]
//! serialises through [`Manifest::write\)], matching the Python format.

use crate::models::chunk::Chunk;
use crate::models::manifest::{CDL, ChunkInfo, ChunkPart, CustomFields, FileManifest, FML, Manifest, ManifestMeta};
use anyhow::Result;
use log::{debug, info, warn};
use sha1::{Digest, Sha1};
use std::collections::HashMap;
use std::fs;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::SystemTime;
use tempfile::NamedTempFile;
use wildmatch::WildMatch;

/// Maximum chunk payload size (1 MiB), matching Python's `1024 * 1024\).
const MAX_CHUNK: u64 = 1024 * 1024;

/// Helper to determine if a filename matches the filter patterns.
///
/// Mirrors Python's `_filename_matches\).
pub fn filename_matches(filename: &str, patterns: &[String]) -> bool {
    for pattern in patterns {
        // Pattern is a directory, just check if path starts with it
        if pattern.ends_with('/') && filename.starts_with(pattern) {
            return true;
        }
        // Check if pattern is a suffix of filename
        if filename.ends_with(pattern) {
            return true;
        }
        // Check if pattern with wildcards ('*') matches
        if WildMatch::new(pattern).matches(filename) {
            return true;
        }
    }
    false
}

/// Save-game packaging helper, ported from Python's `SaveGameHelper\).
pub struct SaveGameHelper {
    /// Created chunk/manifest temporary files, keyed by their logical path.
    pub files: HashMap<String, NamedTempFile>,
}

impl SaveGameHelper {
    pub fn new() -> Self {
        Self {
            files: HashMap::new(),
        }
    }

    /// Finalise a chunk: write its payload to a temporary file and record the
    /// corresponding [`ChunkInfo\).
    ///
    /// Mirrors Python's `finalize_chunk\).
    pub fn finalize_chunk(&mut self, chunk: &mut Chunk) -> ChunkInfo {
        let mut ci = ChunkInfo::new(18);
        ci.guid = chunk.guid;
        ci.hash = chunk.hash;
        ci.sha_hash = chunk.sha_hash.unwrap_or([0u8; 20]);
        let path = ci.path();
        let mut tmp_file = NamedTempFile::new().expect("failed to create temp file");
        self.files.insert(path.clone(), tmp_file);
        let tf = self.files.get_mut(&path).expect("temp file just inserted");
        let file_size = chunk.write(tf, true).expect("failed to write chunk");
        ci.file_size = file_size as i64;
        ci.window_size = chunk.uncompressed_size;
        let _ = tf.seek(SeekFrom::Start(0));
        ci
    }

    /// Package a folder of save files into chunks and a manifest.
    ///
    /// Mirrors Python's `package_savegame\). Returns the temporary files
    /// keyed by logical path (chunk files plus one manifest file).
    ///
    pub fn package_savegame(&mut self, input_folder: &str, app_name: &str, epic_id: &str,
        cloud_folder: &str, cloud_folder_mac: &str, include_filter: Option<&[String]>,
        exclude_filter: Option<&[String]>, manifest_dt: Option<i64>) -> Result<&HashMap<String, NamedTempFile>> {
        let mut m = Manifest::new();
        m.meta = ManifestMeta::new();
        m.chunk_data_list = CDL::new();
        m.file_manifest_list = FML::new();
        m.custom_fields = CustomFields::new();

        // create metadata for savegame
        m.meta.app_name = format!("{app_name}{epic_id}");
        let manifest_dt = manifest_dt.unwrap_or_else(|| {
            SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0)
        });
        m.meta.build_version = chrono::DateTime::from_timestamp(manifest_dt, 0)
            .map(|dt| dt.format("%Y.%m.%d-%H.%M.%S").to_string())
            .unwrap_or_default();
        m.custom_fields.set("CloudSaveFolder".to_string(), cloud_folder.to_string());
        if !cloud_folder_mac.is_empty() {
            m.custom_fields.set("CloudSaveFolder_MAC".to_string(), cloud_folder_mac.to_string());
        }

        info!("Packing savegame for {app_name:?}, input folder: {input_folder:?}");

        let input = Path::new(input_folder);
        let mut files: Vec<PathBuf> = Vec::new();
        for entry in walkdir::WalkDir::new(input) {
            let entry = entry?;
            if entry.file_type().is_file() {
                let _file_path = entry.path().to_path_buf();
                let _file_path_rel = _file_path.strip_prefix(input)
                    .map(|p| p.to_string_lossy().replace('\\', "/").to_string())
                    .unwrap_or_default();

                if let Some(inc) = include_filter {
                    if !filename_matches(&_file_path_rel, inc) {
                        debug!("Excluding {_file_path_rel:?} (does not match include filter)");
                        continue;
                    }
                } else if let Some(exc) = exclude_filter {
                    if filename_matches(&_file_path_rel, exc) {
                        debug!("Excluding {_file_path_rel:?} (does match exclude filter)");
                        continue;
                    }
                }

                files.push(_file_path);
            }
        }

        if files.is_empty() {
            if include_filter.is_some() || exclude_filter.is_some() {
                warn!("No save files matching the specified filters have been found.");
            }
            return Ok(&self.files);
        }

        let mut chunk_num = 0u32;
        let mut cur_chunk: Option<Chunk> = None;
        let mut cur_buffer: Option<Vec<u8>> = None;

        files.sort_by(|a, b| a.to_string_lossy().to_lowercase().cmp(&b.to_string_lossy().to_lowercase()));

        for _file in files {
            let s = fs::metadata(&_file)?;
            let mut f = FileManifest::default();
            // get relative path for manifest
            f.filename = _file.strip_prefix(input)
                .map(|p| p.to_string_lossy().replace('\\', "/").to_string())
                .unwrap_or_default();
            debug!("Processing file {:?}", f.filename);
            f.file_size = s.len();
            let mut fhash = Sha1::new();

            let mut cf = fs::File::open(&_file)?;
            let mut remaining = s.len();
            while remaining > 0 {
                if cur_chunk.is_none() { // create new chunk
                    if let Some(b) = cur_buffer.take() {
                        drop(b);
                    }
                    cur_buffer = Some(Vec::new());
                    chunk_num += 1;
                    cur_chunk = Some(Chunk::new());
                }

                // create chunk part and write it to chunk buffer
                let chunk_ref = cur_chunk.as_mut().unwrap();
                let buf_len = cur_buffer.as_ref().unwrap().len() as u64;
                let cp_size = remaining.min(MAX_CHUNK - buf_len);
                let cp = ChunkPart::new(
                    chunk_ref.guid,
                    buf_len as u32,
                    cp_size as u32,
                    (s.len() - remaining) as u32,
                );
                let mut tmp = vec![0u8; cp_size as usize];
                cf.read_exact(&mut tmp)?;
                if tmp.is_empty() {
                    warn!("Got EOF for {:?} with {} bytes remaining! File may have been corrupted/modified.", f.filename, remaining);
                    break;
                }
                cur_buffer.as_mut().unwrap().extend_from_slice(&tmp);
                fhash.update(&tmp); // update sha1 hash with new data
                f.chunk_parts.push(cp);

                remaining -= cp_size;

                if cur_buffer.as_ref().unwrap().len() as u64 >= MAX_CHUNK {
                    let mut chunk = cur_chunk.take().unwrap();
                    chunk.set_data(cur_buffer.take().unwrap())?;
                    let ci = self.finalize_chunk(&mut chunk);
                    info!("Chunk #{} {:?} created", chunk_num, ci.path());
                    m.chunk_data_list.elements.push(ci);
                }
            }

            f.hash = fhash.finalize().to_vec();
            m.file_manifest_list.elements.push(f);
        }

        // write remaining chunk if it exists
        if let Some(mut chunk) = cur_chunk.take() {
            chunk.set_data(cur_buffer.take().unwrap_or_default())?;
            let ci = self.finalize_chunk(&mut chunk);
            info!("Chunk #{} {:?} created", chunk_num, ci.path());
            m.chunk_data_list.elements.push(ci);
        }

        // Finally write/serialize manifest into another temporary file
        let _m_filename = format!("manifests/{}.manifest", m.meta.build_version);
        let mut tmp_file = NamedTempFile::new()?;
        let _m_size = m.write(&mut tmp_file, true)?;
        let _ = tmp_file.seek(SeekFrom::Start(0));
        info!("Manifest {_m_filename:?} written ({_m_size} bytes)");
        self.files.insert(_m_filename, tmp_file);

        // return dict with created files for uploading/whatever
        Ok(&self.files)
    }

    /// List files under `save_folder\) matching the include/exclude filters.
    ///
    /// Mirrors Python's `get_deletion_list\).
    pub fn get_deletion_list(&self, save_folder: &str, include_filter: Option<&[String]>,
        exclude_filter: Option<&[String]>) -> Vec<String> {
        let mut files = Vec::new();
        for entry in walkdir::WalkDir::new(save_folder).into_iter().filter_map(|e| e.ok()) {
                if entry.file_type().is_file() {
                    let _file_path_rel = entry.path().strip_prefix(save_folder)
                        .map(|p| p.to_string_lossy().replace('\\', "/").to_string())
                        .unwrap_or_default();

                    if let Some(inc) = include_filter {
                        if !filename_matches(&_file_path_rel, inc) {
                            debug!("Excluding {_file_path_rel:?} (does not match include filter)");
                            continue;
                        }
                    } else if let Some(exc) = exclude_filter {
                        if filename_matches(&_file_path_rel, exc) {
                            debug!("Excluding {_file_path_rel:?} (does match exclude filter)");
                            continue;
                        }
                    }

                    files.push(_file_path_rel);
                }
            }
        files
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filename_matches_suffix_and_wildcard() {
        assert!(filename_matches("saves/foo.sav", &["saves/".to_string()]));
        assert!(filename_matches("data/foo.sav", &[".sav".to_string()]));
        // fnmatch matches the WHOLE relative path (Python fnmatch semantics):
        // a bare "level*.sav" does NOT match "data/level1.sav".
        assert!(filename_matches("data/level1.sav", &["data/level*.sav".to_string()]));
        assert!(!filename_matches("data/level1.sav", &["level*.sav".to_string()]));
        assert!(!filename_matches("data/foo.txt", &[".sav".to_string()]));
    }
}


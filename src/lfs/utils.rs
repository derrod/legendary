//! LFS filesystem utilities: locked JSON data, file validation, filename cleaning.
//
//! Port of `legendary/lfs/utils.py`.
//
//! Deviations from the Python original:
//! - filelock is replaced by the fs2 crate (blocking exclusive file lock).
//! - validate_files is a lazy Iterator (like the Python generator) yielding
//!   (VerifyResult, path, hash_hex, bytes_read); large-file progress is reported
//!   with log instead of being printed to stdout.
//! - LockedJSONData writes the JSON file back automatically on Drop (mirrors
//!   __exit__); write errors are logged instead of propagated. Mutations must go
//!   through set_data / clear so the dirty check can detect them. Unlike the
//!   Python data setter, set_data cannot receive None (Value is non-nullable);
//!   use clear() to reset the data.
//! - Only sha1 is supported as the hash algorithm; Python's hashlib.new accepts
//!   any algorithm available in OpenSSL.
//! - get_dir_size ignores walk errors (missing/unreadable entries are skipped).

use std::fs::{self, File};
use std::io::{BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::time::Instant;

use fs2::FileExt;
use hex;
use log::{debug, error};
use serde_json::{Map, Value};
use sha1::{Digest, Sha1};
use thiserror::Error;

use crate::lfs::wine_helpers::case_insensitive_file_search;
use crate::models::game::VerifyResult;

/// Errors raised by the LFS utilities.
#[derive(Debug, Error)]
pub enum Error {
    #[error("no files to validate")]
    EmptyFileList,
    #[error("path does not exist: {0:?}")]
    PathMissing(PathBuf),
    #[error("unsupported hash algorithm {0:?}; only sha1 is supported")]
    UnsupportedHash(String),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
}

pub type Result<T> = std::result::Result<T, Error>;

const CHUNK_SIZE: usize = 1024 * 1024;
const LARGE_FILE_THRESHOLD: u64 = 1024 * 1024 * 512; // 512 MiB

/// Characters removed from filenames by clean_filename (Windows-incompatible chars).
const INVALID_FILENAME_CHARS: &[char] = &['<', '>', ':', '"', '/', '\\', '|', '?', '*'];

/// Delete path. When recursive is true the whole tree is removed, otherwise only
/// the directory itself (it must be empty). Mirrors Python's delete_folder.
pub fn delete_folder(path: &str, recursive: bool) -> bool {
    let result = if recursive {
        fs::remove_dir_all(path)
    } else {
        fs::remove_dir(path)
    };
    if let Err(e) = result {
        error!("Failed deleting {}: {e:?}", path);
        false
    } else {
        debug!("Deleted {} (recursive={})", path, recursive);
        true
    }
}

/// Delete a list of files from path, optionally removing now-empty directories and
/// the root directory. Mirrors Python's delete_filelist.
pub fn delete_filelist(
    path: &str,
    filenames: &[String],
    delete_root_directory: bool,
    silent: bool,
    case_insensitive: bool,
) -> bool {
    let mut dirs: Vec<String> = Vec::new();
    let mut no_error = true;

    // delete all files that were installed
    for filename in filenames {
        let filename_lossy = Path::new(filename).to_string_lossy();
        let (dir, file_name) = filename_lossy
            .rsplit_once('/')
            .unwrap_or(("", filename.as_str()));
        if !dir.is_empty() {
            dirs.push(dir.to_string());
        }

        let mut full_path = PathBuf::from(path);
        full_path.push(dir);
        full_path.push(file_name);
        if case_insensitive {
            full_path = PathBuf::from(case_insensitive_file_search(
                &full_path.to_string_lossy(),
            ));
        }
        match fs::remove_file(&full_path) {
            Ok(()) => debug!("Deleted file {}", full_path.display()),
            Err(e) => {
                if !silent {
                    error!("Failed deleting file {} with {:?}", filename, e);
                }
                no_error = false;
            }
        }
    }

    // add intermediate directories that would have been missed otherwise
    let mut parents = Vec::new();
    for dir in &dirs {
        let mut head = Path::new(dir);
        while let Some(parent) = head.parent() {
            let parent_str = parent.to_string_lossy();
            if parent_str.is_empty() {
                break;
            }
            parents.push(parent_str.to_string());
            head = parent;
        }
    }
    dirs.extend(parents);
    dirs.sort();
    dirs.dedup();

    // remove all directories (deepest first)
    dirs.sort_by_key(|dir| std::cmp::Reverse(dir.len()));
    for dir in &dirs {
        let mut dir_path = PathBuf::from(path);
        dir_path.push(dir);
        if case_insensitive {
            dir_path = PathBuf::from(case_insensitive_file_search(
                &dir_path.to_string_lossy(),
            ));
        }
        match fs::remove_dir(&dir_path) {
            Ok(()) => debug!("Removed directory {}", dir_path.display()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                if !silent {
                    error!("Failed removing directory \"{}\" with {:?}", dir, e);
                }
                no_error = false;
            }
        }
    }

    if delete_root_directory {
        if let Err(e) = fs::remove_dir(path) {
            if !silent {
                error!("Removing game directory failed with {e:?}");
            }
        }
    }

    no_error
}

/// Validate the files in filelist against the provided hashes, yielding
/// (VerifyResult, path, hash_hex, bytes_read) tuples. Mirrors Python's
/// validate_files generator.
pub struct ValidateFiles {
    base_path: PathBuf,
    entries: Vec<(String, String)>,
    index: usize,
    hash_type: String,
    large_file_threshold: u64,
    case_insensitive: bool,
}

impl ValidateFiles {
    /// Build a validator. Returns an error if filelist is empty or base_path
    /// does not exist (mirrors Python's upfront ValueError / OSError).
    pub fn new(
        base_path: &str,
        filelist: &[(String, String)],
        hash_type: Option<&str>,
        large_file_threshold: Option<u64>,
        case_insensitive: bool,
    ) -> Result<Self> {
        if filelist.is_empty() {
            return Err(Error::EmptyFileList);
        }
        if !Path::new(base_path).exists() {
            return Err(Error::PathMissing(PathBuf::from(base_path)));
        }
        let hash_type = hash_type.unwrap_or("sha1").to_string();
        if hash_type != "sha1" {
            return Err(Error::UnsupportedHash(hash_type));
        }
        Ok(Self {
            base_path: PathBuf::from(base_path),
            entries: filelist.to_vec(),
            index: 0,
            hash_type,
            large_file_threshold: large_file_threshold.unwrap_or(LARGE_FILE_THRESHOLD),
            case_insensitive,
        })
    }
}

/// Convenience wrapper around ValidateFiles::new with the Python defaults
/// (hash_type = "sha1", large_file_threshold = 512 MiB).
pub fn validate_files(
    base_path: &str,
    filelist: &[(String, String)],
    hash_type: Option<&str>,
    large_file_threshold: Option<u64>,
    case_insensitive: bool,
) -> Result<ValidateFiles> {
    ValidateFiles::new(base_path, filelist, hash_type, large_file_threshold, case_insensitive)
}

impl Iterator for ValidateFiles {
    type Item = (VerifyResult, String, String, u64);

    fn next(&mut self) -> Option<Self::Item> {
        // clippy never_loop: every body path returns, so this is an `if`
        // (the iterator yields one entry per call).
        if self.index < self.entries.len() {
            let (file_path, file_hash) = self.entries[self.index].clone();
            self.index += 1;

            let mut full_path = self.base_path.join(&file_path);
            if self.case_insensitive {
                full_path = PathBuf::from(case_insensitive_file_search(
                    &full_path.to_string_lossy(),
                ));
            }

            if !full_path.try_exists().unwrap_or(false) {
                return Some((VerifyResult::FileMissing, file_path, String::new(), 0));
            }

            let metadata = match fs::metadata(&full_path) {
                Ok(m) => m,
                Err(e) => {
                    error!("Could not stat {}: {:?}", file_path, e);
                    return Some((VerifyResult::OtherError, file_path, String::new(), 0));
                }
            };
            let size = metadata.len();

            let mut show_progress = false;
            let mut interval = 0u64;
            let start_time = Instant::now();
            if size > self.large_file_threshold {
                show_progress = true;
                interval = (size / (1024 * 1024)) / 100;
            }

            match File::open(&full_path) {
                Ok(f) => {
                    let mut reader = BufReader::new(f);
                    let mut hasher = Sha1::new();
                    let mut bytes_read = 0u64;
                    let mut i = 0u64;
                    let mut buf = [0u8; CHUNK_SIZE];
                    let mut read_error = None;
                    loop {
                        match reader.read(&mut buf) {
                            Ok(0) => break,
                            Ok(n) => {
                                hasher.update(&buf[..n]);
                                bytes_read += n as u64;
                                if show_progress && interval > 0 && i % interval == 0 {
                                    let pos = bytes_read as f64;
                                    let perc = (pos / size as f64) * 100.0;
                                    let elapsed = start_time.elapsed().as_secs_f64();
                                    let speed = if elapsed > 0.0 {
                                        pos / 1024.0 / 1024.0 / elapsed
                                    } else {
                                        0.0
                                    };
                                    debug!(
                                        "Verifying large file \"{}\": {:.0}% ({:.1}/{:.1} MiB) [{:.1} MiB/s]",
                                        file_path,
                                        perc,
                                        pos / 1024.0 / 1024.0,
                                        size as f64 / 1024.0 / 1024.0,
                                        speed,
                                    );
                                }
                                i += 1;
                            }
                            Err(e) => {
                                read_error = Some(e);
                                break;
                            }
                        }
                    }
                    if let Some(e) = read_error {
                        error!("Could not verify \"{}\" reading failed with {:?}", file_path, e);
                        return Some((
                            VerifyResult::OtherError,
                            file_path,
                            String::new(),
                            bytes_read,
                        ));
                    }
                    let result_hash = hex::encode(hasher.finalize().as_slice());
                    let result = if file_hash == result_hash {
                        VerifyResult::HashMatch
                    } else {
                        VerifyResult::HashMismatch
                    };
                    return Some((result, file_path, result_hash, bytes_read));
                }
                Err(e) => {
                    error!("Could not verify \"{}\" opening failed with: {:?}", file_path, e);
                    return Some((VerifyResult::OtherError, file_path, String::new(), 0));
                }
            }
        }
        None
    }
}

/// Remove characters that are invalid on Windows from a filename.
pub fn clean_filename(filename: &str) -> String {
    filename
        .chars()
        .filter(|c| !INVALID_FILENAME_CHARS.contains(c))
        .collect()
}

/// Sum the sizes of all files below path (recursive). Mirrors Python's
/// get_dir_size (Path(path).glob('**/*')).
pub fn get_dir_size(path: &str) -> u64 {
    walkdir::WalkDir::new(path)
        .into_iter()
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.file_type().is_file())
        .filter_map(|entry| entry.metadata().ok().map(|metadata| metadata.len()))
        .sum()
}

/// JSON data guarded by an exclusive file lock.
///
/// Mirrors Python's LockedJSONData (a FileLock subclass). The lock is acquired
/// in LockedJSONData::new and held until the instance is dropped. On drop, the
/// JSON file is written back if the data changed (mirrors __exit__); write errors
/// are logged instead of propagated.
pub struct LockedJSONData {
    _lock: File,
    file_path: PathBuf,
    data: Option<Value>,
    initial_data: Option<Value>,
}

impl LockedJSONData {
    /// Open (or create) lock_file + ".lock", acquire an exclusive lock, and load
    /// the JSON file at lock_file if it exists.
    pub fn new(lock_file: &str) -> Result<Self> {
        let lock_path = format!("{lock_file}.lock");
        let lock = fs::File::options()
            .create(true)
            .read(true)
            .write(true)
            .open(&lock_path)?;
        lock.lock_exclusive()?;

        let file_path = PathBuf::from(lock_file);
        let data = if file_path.try_exists().unwrap_or(false) {
            let mut contents = String::new();
            File::open(&file_path)?.read_to_string(&mut contents)?;
            Some(serde_json::from_str(&contents)?)
        } else {
            None
        };
        let initial_data = data.clone();
        debug!("Locked JSON data at {file_path:?}");
        Ok(Self {
            _lock: lock,
            file_path,
            data,
            initial_data,
        })
    }

    /// Borrow the currently loaded JSON data, if any.
    pub fn data(&self) -> Option<&Value> {
        self.data.as_ref()
    }

    /// Replace the loaded data. Marks the file as dirty so it is written back on
    /// drop (or LockedJSONData::save).
    pub fn set_data(&mut self, new_data: Value) {
        self.data = Some(new_data);
    }

    /// Reset the loaded data to None (marks the file as dirty).
    pub fn clear(&mut self) {
        self.data = None;
    }

    /// Write the data back to the JSON file if it changed. Called automatically on
    /// Drop; call explicitly to surface write errors.
    pub fn save(&self) -> Result<()> {
        if self.data == self.initial_data {
            return Ok(());
        }
        match &self.data {
            Some(data) => {
                let sorted = sort_json_keys(data);
                let text = serde_json::to_string_pretty(&sorted)?;
                let mut file = fs::File::create(&self.file_path)?;
                file.write_all(text.as_bytes())?;
                debug!("Wrote JSON data to {:?}", self.file_path);
                Ok(())
            }
            None => {
                if self.file_path.try_exists().unwrap_or(false) {
                    fs::remove_file(&self.file_path)?;
                    debug!("Removed JSON file {:?}", self.file_path);
                }
                Ok(())
            }
        }
    }
}

impl Drop for LockedJSONData {
    fn drop(&mut self) {
        if let Err(e) = self.save() {
            error!("Failed to save locked JSON data {:?}: {:?}", self.file_path, e);
        }
    }
}

/// Recursively sort object keys, mirroring json.dump(..., sort_keys=True).
pub(crate) fn sort_json_keys(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut entries: Vec<(String, Value)> = map
                .iter()
                .map(|(key, val)| (key.clone(), sort_json_keys(val)))
                .collect();
            entries.sort_by(|a, b| a.0.cmp(&b.0));
            let mut out = Map::new();
            for (key, val) in entries {
                out.insert(key, val);
            }
            Value::Object(out)
        }
        Value::Array(arr) => Value::Array(arr.iter().map(sort_json_keys).collect()),
        other => other.clone(),
    }
}

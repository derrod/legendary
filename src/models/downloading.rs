//! Download task and result data models.
//!
//! Port of legendary/models/downloading.py.
//!
//! All dataclasses become Rust structs with #[derive(Debug, Clone)] and
//! Default where sensible. Python's Optional fields become Option<T>.
//! TaskFlags is a bitflags port of the Python Flag enum.
//!
//! Deviations:
//! * DownloaderTaskResult and WriterTaskResult embed the parent task fields
//!   directly (Python inheritance) instead of subclassing.
//! * AnalysisResult / ConditionCheckResult use Default::default() for the
//!   zero state; sets are HashSet<String>.
//! * TerminateWorkerTask is a unit struct.

use bitflags::bitflags;
use crate::models::manifest::ManifestComparison;
use std::collections::HashSet;

/// Segment of the shared memory used for one Chunk.
#[derive(Debug, Clone, Default)]
pub struct SharedMemorySegment {
    pub offset: i64,
    pub end: i64,
}

impl SharedMemorySegment {
    pub fn size(&self) -> i64 {
        self.end - self.offset
    }
}
/// Task submitted to the download worker.
#[derive(Debug, Clone)]
pub struct DownloaderTask {
    pub url: String,
    pub chunk_guid: i64,
    pub shm: SharedMemorySegment,
}

/// Result of DownloaderTask provided by download workers.
#[derive(Debug, Clone)]
pub struct DownloaderTaskResult {
    pub url: String,
    pub chunk_guid: i64,
    pub shm: SharedMemorySegment,
    pub success: bool,
    pub size_downloaded: Option<i64>,
    pub size_decompressed: Option<i64>,
}

/// A task describing a single read of a (partial) chunk from memory or an existing file.
#[derive(Debug, Clone, Default)]
pub struct ChunkTask {
    pub chunk_guid: i64,
    pub chunk_offset: i64,
    pub chunk_size: i64,
    pub cleanup: bool,
    pub chunk_file: Option<String>,
}
/// Flags describing a filesystem operation.
bitflags! {
    #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
    pub struct TaskFlags: u32 {
        const NONE = 0;
        const OPEN_FILE = 1 << 0;
        const CLOSE_FILE = 1 << 1;
        const DELETE_FILE = 1 << 2;
        const CREATE_EMPTY_FILE = 1 << 3;
        const CREATE_SYMLINK = 1 << 4;
        const RENAME_FILE = 1 << 5;
        const RELEASE_MEMORY = 1 << 6;
        const MAKE_EXECUTABLE = 1 << 7;
        const SILENT = 1 << 8;
    }
}

/// bitflags structs don't auto-derive Default; mirror Python's Flag(0) default.
impl Default for TaskFlags {
    fn default() -> Self {
        Self::empty()
    }
}

/// A task describing some operation on the filesystem.
#[derive(Debug, Clone)]
pub struct FileTask {
    pub filename: String,
    pub flags: TaskFlags,
    pub old_file: Option<String>,
}

/// Task for FileWriter worker process, describing an operation on the filesystem.
#[derive(Debug, Clone, Default)]
pub struct WriterTask {
    pub filename: String,
    pub flags: TaskFlags,
    pub chunk_offset: i64,
    pub chunk_size: i64,
    pub chunk_guid: Option<i64>,
    pub shared_memory: Option<SharedMemorySegment>,
    pub old_file: Option<String>,
    pub cache_file: Option<String>,
}
/// Result from the FileWriter worker.
#[derive(Debug, Clone, Default)]
pub struct WriterTaskResult {
    pub filename: String,
    pub flags: TaskFlags,
    pub chunk_offset: i64,
    pub chunk_size: i64,
    pub chunk_guid: Option<i64>,
    pub shared_memory: Option<SharedMemorySegment>,
    pub old_file: Option<String>,
    pub cache_file: Option<String>,
    pub success: bool,
    pub size: i64,
}
/// Status update object sent from the manager to the CLI/GUI to update status indicators.
#[derive(Debug, Clone, Default)]
pub struct UIUpdate {
    pub progress: f64,
    pub download_speed: f64,
    pub write_speed: f64,
    pub read_speed: f64,
    pub memory_usage: f64,
    pub current_filename: Option<String>,
}
/// Result of processing a manifest for downloading.
#[derive(Debug, Clone, Default)]
pub struct AnalysisResult {
    pub dl_size: i64,
    pub uncompressed_dl_size: i64,
    pub install_size: i64,
    pub disk_space_delta: i64,
    pub reuse_size: i64,
    pub biggest_file_size: i64,
    pub unchanged_size: i64,
    pub biggest_chunk: i64,
    pub min_memory: i64,
    pub num_chunks: i64,
    pub num_chunks_cache: i64,
    pub num_files: i64,
    pub removed: i64,
    pub added: i64,
    pub changed: i64,
    pub unchanged: i64,
    pub manifest_comparison: Option<ManifestComparison>,
}
/// Result of install condition checks.
#[derive(Debug, Clone, Default)]
pub struct ConditionCheckResult {
    pub failures: Option<HashSet<String>>,
    pub warnings: Option<HashSet<String>>,
}

/// Universal task to signal a worker to exit.
#[derive(Debug, Clone, Copy, Default)]
pub struct TerminateWorkerTask;

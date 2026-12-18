//! Parallel download manager, ported from Python legendary/downloader/mp/manager.py.
//!
//! The Python original runs DLManager as a multiprocessing.Process and drives worker
//! processes through multiprocessing queues plus a POSIX shared memory segment. This
//! port keeps the same orchestration logic but runs workers as threads.
//!
//! Consolidated deviations from the Python original:
//!
//! - Threading model: DLManager is a plain struct, not a Process subclass; the caller
//!   chooses which thread runs run(). The three orchestration handlers (download job
//!   manager, download results handler, writer results handler) run as threads fed by
//!   owned/cloned state instead of sharing the manager object, because Rust cannot
//!   share &mut self across threads.
//! - Queues: multiprocessing.Queue becomes per-worker std::sync::mpsc channels (an
//!   mpsc Receiver is neither Clone nor Sync). The manager distributes tasks
//!   round-robin instead of workers competing for one shared queue; channels are
//!   unbounded, so Python queue-full timeouts degenerate into disconnected-channel
//!   checks.
//! - Shared memory: the POSIX SharedMemory becomes an owned zero-filled
//!   Arc<Mutex<Vec<u8>>> (workers::ShmBuffer); there is no close/unlink step.
//! - Task lists: Python mixes FileTask and ChunkTask in one deque; Rust wraps both in
//!   the MgrTask enum. chunks_to_dl holds u128 chunk GUIDs, while task types store
//!   chunk_guid as i64, so GUIDs are cast through i64 in both directions.
//! - Retry resubmission: Python DownloaderTaskResult subclasses DownloaderTask and is
//!   resubmitted as-is; this port rebuilds a DownloaderTask from the result fields.
//! - Error handling: Python MemoryError/ValueError/KeyError raises become Err or
//!   warnings (resume-file reader, chunk lookup, missing resume hash paths). Python
//!   ZeroDivisionError on an empty chunk list becomes 100 percent progress.
//! - Shutdown: Python process terminate()/timed joins become unconditional
//!   JoinHandle::join (Rust threads cannot be force-killed); the final exit(0) becomes
//!   Ok(()). KeyboardInterrupt handling is omitted (no signal hook in this port).
//! - Logging: QueueHandler and per-logger names are replaced by log-crate macros
//!   targeting DLM; log.fatal maps to error (the log crate has no fatal level).
//! - Filters: Python run_analysis filter arguments accept a string or a list; this
//!   port takes Option<Vec<String>> only.
//! - python cpu_count() becomes std::thread::available_parallelism.
use anyhow::{anyhow, Result};
use std::cmp::min;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use log::{debug, error, info, warn};

use crate::downloader::mp::workers::{
    DlQueueItem, DLWorker, FileQueueItem, FileQueueOutput, FileWorker, ShmBuffer,
};
use crate::models::downloading::{
    AnalysisResult, ChunkTask, DownloaderTask, DownloaderTaskResult, FileTask,
    SharedMemorySegment, TaskFlags, TerminateWorkerTask, UIUpdate, WriterTask, WriterTaskResult,
};
use crate::models::manifest::{CDL, FileManifest, Manifest, ManifestComparison};

/// Logging macros that mirror the Python DLM logger name.
macro_rules! dlm_debug {
    ($($arg:tt)*) => { debug!(target: "DLM", $($arg)*) };
}
macro_rules! dlm_info {
    ($($arg:tt)*) => { info!(target: "DLM", $($arg)*) };
}
macro_rules! dlm_warn {
    ($($arg:tt)*) => { warn!(target: "DLM", $($arg)*) };
}
macro_rules! dlm_error {
    ($($arg:tt)*) => { error!(target: "DLM", $($arg)*) };
}
/// Tagged wrapper for the two task kinds the Python manager mixes in one deque.
#[derive(Debug, Clone)]
pub enum MgrTask {
    /// A filesystem task (open/close/rename/delete/symlink/etc).
    File(FileTask),
    /// A chunk task produced during analysis, queued for writing.
    Chunk(ChunkTask),
}

/// Orchestrates download workers and file workers for a manifest install.
///
/// Port of the Python DLManager class. Unlike the original it is not a process;
/// the caller owns it and decides where run() executes.
pub struct DLManager {
    // --- configuration (constructor parameters) ---
    /// Base URL prepended to chunk download paths.
    pub base_url: String,
    /// Install directory.
    pub dl_dir: PathBuf,
    /// Cache directory for chunks (default: dl_dir/.cache).
    pub cache_dir: PathBuf,
    /// Decryption secrets keyed by manifest secret.
    pub manifest_secrets: HashMap<String, String>,
    /// Number of download/file workers (0 means auto: min(cpu_count * 2, 16)).
    pub max_workers: usize,
    /// Per-request download timeout in seconds.
    pub dl_timeout: f64,
    /// Optional bind addresses.
    pub bind_ips: Vec<String>,
    /// Whether the target filesystem is case-insensitive.
    pub case_insensitive: bool,
    /// Upper bound for the shared memory buffer size, in bytes.
    pub max_shared_memory: i64,
    /// Interval between progress updates, in seconds.
    pub update_interval: f64,
    /// Optional resume file listing previously completed files.
    pub resume_file: Option<PathBuf>,
    /// Queue used to relay status info back to GUI/CLI.
    pub status_queue: Option<Sender<UIUpdate>>,

    /// Debug flag kept for parity with the Python implementation.
    pub proc_debug: bool,

    // --- worker channels ---
    /// One task channel per download worker; the Receiver lives in the worker thread.
    pub dl_worker_queue: Vec<Sender<DlQueueItem>>,
    /// One task channel per file worker.
    pub writer_queue: Vec<Sender<FileQueueItem>>,
    /// Download results from all workers.
    pub dl_result_q: Option<Receiver<DownloaderTaskResult>>,
    /// File write results from all workers.
    pub writer_result_q: Option<Receiver<FileQueueOutput>>,

    // --- analysis state ---
    pub analysis: Option<AnalysisResult>,
    /// Pending filesystem and chunk tasks (Python mixes FileTask/ChunkTask here).
    pub tasks: VecDeque<MgrTask>,
    /// Chunk GUIDs (as u128) waiting to be downloaded.
    pub chunks_to_dl: Arc<Mutex<VecDeque<u128>>>,
    /// Chunk data list of the manifest being installed.
    pub chunk_data_list: Option<CDL>,

    // --- shared memory ---
    /// Free shared memory segments available for reuse.
    pub sms: Arc<Mutex<VecDeque<SharedMemorySegment>>>,
    /// The shared memory buffer handed to all workers.
    pub shared_memory: Option<ShmBuffer>,

    // --- resume file ---
    /// Mapping of filename to expected sha1 hex digest.
    pub hash_map: HashMap<String, String>,

    // --- cross-thread runtime information ---
    pub running: Arc<AtomicBool>,
    pub active_tasks: Arc<AtomicI64>,
    /// Spawned worker threads.
    pub children: Vec<JoinHandle<()>>,
    pub threads: Vec<JoinHandle<()>>,
    // Bytes downloaded and decompressed since the last report.
    pub bytes_downloaded_since_last: Arc<AtomicI64>,
    pub bytes_decompressed_since_last: Arc<AtomicI64>,
    // Bytes written since the last report.
    pub bytes_written_since_last: Arc<AtomicI64>,
    // Bytes read since the last report.
    pub bytes_read_since_last: Arc<AtomicI64>,
    // Chunks written since the last report.
    pub num_processed_since_last: Arc<AtomicI64>,
    pub num_tasks_processed_since_last: Arc<AtomicI64>,
}

impl DLManager {
    /// Create a new DLManager, mirroring the Python __init__ signature.
    ///
    /// Deviation: Python default arguments (cache_dir, status_q, resume_file,
    /// bind_ip) are explicit Options here, and max_workers = 0 means auto.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        download_dir: PathBuf,
        base_url: String,
        manifest_secrets: HashMap<String, String>,
        cache_dir: Option<PathBuf>,
        status_q: Option<Sender<UIUpdate>>,
        max_workers: usize,
        update_interval: f64,
        dl_timeout: f64,
        resume_file: Option<PathBuf>,
        max_shared_memory: i64,
        bind_ip: Option<String>,
        case_insensitive: bool,
    ) -> Self {
        let cpu_count = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1);
        let dl_dir = download_dir;
        let cache_dir = cache_dir.unwrap_or_else(|| dl_dir.join(".cache"));
        let bind_ips = match bind_ip {
            Some(s) if !s.is_empty() => s.split(',').map(|p| p.to_string()).collect(),
            _ => Vec::new(),
        };
        let max_workers = if max_workers == 0 {
            min(cpu_count * 2, 16)
        } else {
            max_workers
        };
        Self {
            base_url,
            dl_dir,
            cache_dir,
            manifest_secrets,
            max_workers,
            dl_timeout,
            bind_ips,
            case_insensitive,
            max_shared_memory,
            update_interval,
            resume_file,
            status_queue: status_q,
            proc_debug: false,
            dl_worker_queue: Vec::new(),
            writer_queue: Vec::new(),
            dl_result_q: None,
            writer_result_q: None,
            analysis: None,
            tasks: VecDeque::new(),
            chunks_to_dl: Arc::new(Mutex::new(VecDeque::new())),
            chunk_data_list: None,
            sms: Arc::new(Mutex::new(VecDeque::new())),
            shared_memory: None,
            hash_map: HashMap::new(),
            running: Arc::new(AtomicBool::new(true)),
            active_tasks: Arc::new(AtomicI64::new(0)),
            children: Vec::new(),
            threads: Vec::new(),
            bytes_downloaded_since_last: Arc::new(AtomicI64::new(0)),
            bytes_decompressed_since_last: Arc::new(AtomicI64::new(0)),
            bytes_written_since_last: Arc::new(AtomicI64::new(0)),
            bytes_read_since_last: Arc::new(AtomicI64::new(0)),
            num_processed_since_last: Arc::new(AtomicI64::new(0)),
            num_tasks_processed_since_last: Arc::new(AtomicI64::new(0)),
        }
    }
}

impl DLManager {
    /// Run analysis on the manifest and old manifest (if any), returning a result
    /// summarizing resources required to install the provided manifest.
    ///
    /// Python: run_analysis(manifest, old_manifest=None, patch=True, resume=True,
    /// file_prefix_filter, file_exclude_filter, file_install_tag,
    /// processing_optimization=False) -> AnalysisResult.
    ///
    /// Deviations: Python filter arguments accept a string or a list; this port only
    /// takes Option<Vec<String>> (callers wrap single values). Python raises
    /// MemoryError when the cache exceeds shared memory; this port returns Err.
    /// The crate FML/CDL lazy getters need &mut self, so the manifest lists are
    /// cloned locally (Python shares references).
    #[allow(clippy::too_many_arguments)]
    pub fn run_analysis(
        &mut self,
        manifest: &Manifest,
        old_manifest: Option<&Manifest>,
        patch: bool,
        resume: bool,
        file_prefix_filter: Option<Vec<String>>,
        file_exclude_filter: Option<Vec<String>>,
        file_install_tag: Option<Vec<String>>,
        processing_optimization: bool,
    ) -> Result<AnalysisResult> {
        let mut analysis_res = AnalysisResult::default();
        analysis_res.install_size = manifest.file_manifest_list.elements.iter().map(|fm| fm.file_size as i64).sum();
        analysis_res.biggest_chunk = manifest.chunk_data_list.elements.iter().map(|c| c.window_size as i64).max().unwrap_or_default();
        analysis_res.biggest_file_size = manifest.file_manifest_list.elements.iter().map(|fm| fm.file_size as i64).max().unwrap_or_default();
        let is_1mib = analysis_res.biggest_chunk == 1024 * 1024;
        dlm_debug!("Biggest chunk size: {} bytes (== 1 MiB? {})", analysis_res.biggest_chunk, is_1mib);

        dlm_debug!("Creating manifest comparison...");
        let mut mc = ManifestComparison::create(manifest, old_manifest);

        // The crate lazy getters need &mut self; Python shares references,
        // Rust ownership requires owned copies.
        let mut fml = manifest.file_manifest_list.clone();
        let mut cdl = manifest.chunk_data_list.clone();
        let mut old_fml = old_manifest.map(|m| m.file_manifest_list.clone());
        let any_filter = file_prefix_filter.is_some() || file_exclude_filter.is_some() || file_install_tag.is_some();

        if resume {
            let resume_path = self.resume_file.clone().filter(|p| p.exists());
            if let Some(resume_file) = resume_path {
                dlm_info!("Found previously interrupted download. Download will be resumed if possible.");
                // Python wraps the whole read/compare in try/except; a failed read
                // discards partial results and continues as normal.
                let resume_res: Result<(i64, i64, HashSet<String>)> = (|| {
                    let contents = std::fs::read_to_string(&resume_file)?;
                    let mut missing = 0i64;
                    let mut mismatch = 0i64;
                    let mut completed_files: HashSet<String> = HashSet::new();
                    for line in contents.lines() {
                        let line = line.trim();
                        let (file_hash, filename) = match line.split_once(':') {
                            Some((h, f)) => (h, f),
                            None => (line, ""),
                        };
                        let local = self.dl_dir.join(filename);
                        if !local.exists() {
                            dlm_debug!("File does not exist but is in resume file: {:?}", local);
                            missing += 1;
                        } else if file_hash != hex::encode(fml.get_file_by_path(filename)?.sha_hash()) {
                            mismatch += 1;
                        } else {
                            completed_files.insert(filename.to_string());
                        }
                    }
                    Ok((missing, mismatch, completed_files))
                })();
                match resume_res {
                    Ok((missing, mismatch, completed_files)) => {
                        if missing > 0 {
                            dlm_warn!("{} previously completed file(s) are missing, they will be redownloaded.", missing);
                        }
                        if mismatch > 0 {
                            dlm_warn!("{} existing file(s) have been changed and will be redownloaded.", mismatch);
                        }
                        // Remove completed files from changed/added and move them to unchanged.
                        mc.added.retain(|f| !completed_files.contains(f));
                        mc.changed.retain(|f| !completed_files.contains(f));
                        let skipped = completed_files.len();
                        mc.unchanged.extend(completed_files.iter().cloned());
                        dlm_info!("Skipping {} files based on resume data.", skipped);
                    }
                    Err(e) => {
                        dlm_warn!("Reading resume file failed: {:?}, continuing as normal...", e);
                    }
                }
            } else {
                // Basic check if files exist locally, put all missing files into added.
                // This allows new SDL tags to be installed without a repair as well.
                let mut missing_files: HashSet<String> = HashSet::new();
                for fm in fml.elements.iter() {
                    if mc.added.contains(&fm.filename) {
                        continue;
                    }
                    let local = self.dl_dir.join(&fm.filename);
                    if !local.exists() {
                        missing_files.insert(fm.filename.clone());
                    }
                }
                dlm_info!("Found {} missing files.", missing_files.len());
                mc.added.extend(missing_files.iter().cloned());
                mc.changed.retain(|f| !missing_files.contains(f));
                mc.unchanged.retain(|f| !missing_files.contains(f));
            }
        }

        // Install tags are used for selective downloading, e.g. for language packs.
        let mut additional_deletion_tasks: Vec<FileTask> = Vec::new();
        if let Some(file_install_tag) = file_install_tag {
            let files_to_skip: HashSet<String> = fml.elements.iter()
                .filter(|i| {
                    !file_install_tag.iter().any(|fit| {
                        (fit.is_empty() && i.install_tags.is_empty())
                            || i.install_tags.iter().any(|t| t == fit)
                    })
                })
                .map(|i| i.filename.clone())
                .collect();
            dlm_info!("Found {} files to skip based on install tag.", files_to_skip.len());
            mc.added.retain(|f| !files_to_skip.contains(f));
            mc.changed.retain(|f| !files_to_skip.contains(f));
            mc.unchanged.extend(files_to_skip.iter().cloned());
            let mut sorted: Vec<&String> = files_to_skip.iter().collect();
            sorted.sort();
            for fname in sorted {
                additional_deletion_tasks.push(FileTask {
                    filename: fname.clone(),
                    flags: TaskFlags::DELETE_FILE | TaskFlags::SILENT,
                    old_file: None,
                });
            }
        }

        // If an include/exclude prefix has been set: mark all files that are not to
        // be downloaded as unchanged.
        if let Some(file_exclude_filter) = file_exclude_filter {
            let lower: Vec<String> = file_exclude_filter.iter().map(|f| f.to_lowercase()).collect();
            let files_to_skip: HashSet<String> = fml.elements.iter()
                .filter(|i| lower.iter().any(|pfx| i.filename.to_lowercase().starts_with(pfx.as_str())))
                .map(|i| i.filename.clone())
                .collect();
            dlm_info!("Found {} files to skip based on exclude prefix.", files_to_skip.len());
            mc.added.retain(|f| !files_to_skip.contains(f));
            mc.changed.retain(|f| !files_to_skip.contains(f));
            mc.unchanged.extend(files_to_skip.iter().cloned());
        }

        if let Some(file_prefix_filter) = file_prefix_filter {
            let lower: Vec<String> = file_prefix_filter.iter().map(|f| f.to_lowercase()).collect();
            let files_to_skip: HashSet<String> = fml.elements.iter()
                .filter(|i| !lower.iter().any(|pfx| i.filename.to_lowercase().starts_with(pfx.as_str())))
                .map(|i| i.filename.clone())
                .collect();
            dlm_info!("Found {} files to skip based on include prefix(es)", files_to_skip.len());
            mc.added.retain(|f| !files_to_skip.contains(f));
            mc.changed.retain(|f| !files_to_skip.contains(f));
            mc.unchanged.extend(files_to_skip.iter().cloned());
        }

        if any_filter {
            dlm_info!("Remaining files after filtering: {}", mc.added.len() + mc.changed.len());
            // Correct install size after filtering.
            analysis_res.install_size = fml.elements.iter()
                .filter(|fm| mc.added.contains(&fm.filename))
                .map(|fm| fm.file_size as i64)
                .sum();
        }

        analysis_res.removed = mc.removed.len() as i64;
        if !mc.removed.is_empty() {
            dlm_debug!("{} removed files", analysis_res.removed);
        }
        analysis_res.added = mc.added.len() as i64;
        if !mc.added.is_empty() {
            dlm_debug!("{} added files", analysis_res.added);
        }
        analysis_res.changed = mc.changed.len() as i64;
        if !mc.changed.is_empty() {
            dlm_debug!("{} changed files", analysis_res.changed);
        }
        analysis_res.unchanged = mc.unchanged.len() as i64;
        if !mc.unchanged.is_empty() {
            dlm_debug!("{} unchanged files", analysis_res.unchanged);
        }

        let mut processing_optimization = processing_optimization;
        if processing_optimization && fml.elements.len() > 100_000 {
            dlm_warn!("Manifest contains too many files, processing optimizations will be disabled.");
            processing_optimization = false;
        } else if processing_optimization {
            dlm_info!("Processing order optimization is enabled, analysis may take a few seconds longer...");
        }

        // Count references to chunks for determining the runtime cache size later.
        let mut references: HashMap<u128, i64> = HashMap::new();
        let mut fmlist: Vec<FileManifest> = fml.elements.clone();
        fmlist.sort_by_key(|a| a.filename.to_lowercase());

        // Create the reference count for chunks and calculate the additional/temporary
        // disk size required for the install.
        let mut current_tmp_size: i64 = 0;
        for fm in fmlist.iter() {
            self.hash_map.insert(fm.filename.clone(), hex::encode(fm.sha_hash()));

            // Chunks of unchanged files are not downloaded, so we can skip them.
            if mc.unchanged.contains(&fm.filename) {
                analysis_res.unchanged += fm.file_size as i64;
                continue;
            }

            for cp in fm.chunk_parts.iter() {
                *references.entry(cp.guid_num()).or_insert(0) += 1;
            }

            if mc.added.contains(&fm.filename) {
                // If the file was added, it just adds to the delta.
                current_tmp_size += fm.file_size as i64;
                analysis_res.disk_space_delta = current_tmp_size.max(analysis_res.disk_space_delta);
            } else if mc.changed.contains(&fm.filename) {
                // If the file was changed, we need temporary space equal to the full size,
                // but then subtract the size of the old file, as it is deleted on write
                // completion.
                current_tmp_size += fm.file_size as i64;
                analysis_res.disk_space_delta = current_tmp_size.max(analysis_res.disk_space_delta);
                // changed implies an old manifest existed; skip silently otherwise.
                if let Some(of) = old_fml.as_mut() {
                    if let Ok(old_fm) = of.get_file_by_path(&fm.filename) {
                        current_tmp_size -= old_fm.file_size as i64;
                    }
                }
            }
        }

        // Clamp to 0.
        dlm_debug!(
            "Disk space delta: {:.2} MiB",
            analysis_res.disk_space_delta as f64 / 1024.0 / 1024.0
        );

        if processing_optimization {
            let s_time = Instant::now();
            // Reorder the file manifest list to group files that share many chunks.
            // 4 is mostly arbitrary but has shown in testing to be a good choice.
            let min_overlap: usize = 4;
            // Ignore files with less than N chunk parts; this speeds things up dramatically.
            let cp_threshold: usize = 5;

            let mut remaining_files: HashMap<String, HashSet<u128>> = HashMap::new();
            for fm in fmlist.iter() {
                if !mc.unchanged.contains(&fm.filename) {
                    let chunks: HashSet<u128> = fm.chunk_parts.iter().map(|cp| cp.guid_num()).collect();
                    remaining_files.insert(fm.filename.clone(), chunks);
                }
            }
            let mut new_fmlist: Vec<FileManifest> = Vec::new();

            // Iterate over all files that will be downloaded and pair up those that
            // share the most chunks.
            for fm in fmlist.iter() {
                let Some(f_chunks) = remaining_files.remove(&fm.filename) else {
                    continue;
                };
                new_fmlist.push(fm.clone());
                if f_chunks.len() < cp_threshold {
                    continue;
                }

                let mut best_overlap: usize = 0;
                let mut best_match: Option<String> = None;
                for (fname, chunks) in remaining_files.iter() {
                    if chunks.len() < cp_threshold {
                        continue;
                    }
                    let overlap = f_chunks.intersection(chunks).count();
                    if overlap > min_overlap && overlap > best_overlap {
                        best_overlap = overlap;
                        best_match = Some(fname.clone());
                    }
                }

                if let Some(match_name) = best_match {
                    let matched = fml.get_file_by_path(&match_name)?.clone();
                    new_fmlist.push(matched);
                    remaining_files.remove(&match_name);
                }
            }

            fmlist = new_fmlist;
            dlm_debug!(
                "Processing optimizations took {:.1} seconds.",
                s_time.elapsed().as_secs_f64()
            );
        }

        // Determine reusable chunks and prepare a lookup table for reusable ones.
        let mut re_usable: HashMap<String, HashMap<(u128, u32, u32), i64>> = HashMap::new();
        if old_manifest.is_some() && !mc.changed.is_empty() && patch {
            dlm_debug!("Analyzing manifests for re-usable chunks...");
            // changed is non-empty only when an old manifest existed.
            let old_fml_ref = old_fml.as_mut().unwrap();
            for changed in mc.changed.iter() {
                let old_file = old_fml_ref.get_file_by_path(changed)?;
                let new_file = fml.get_file_by_path(changed)?;

                let mut existing_chunks: HashMap<u128, Vec<(i64, i64, i64)>> = HashMap::new();
                let mut off: i64 = 0;
                for cp in old_file.chunk_parts.iter() {
                    let entry = (off, cp.offset as i64, cp.offset as i64 + cp.size as i64);
                    existing_chunks.entry(cp.guid_num()).or_default().push(entry);
                    off += cp.size as i64;
                }

                for cp in new_file.chunk_parts.iter() {
                    let key = (cp.guid_num(), cp.offset, cp.size);
                    if let Some(parts) = existing_chunks.get(&cp.guid_num()) {
                        for (file_o, cp_o, cp_end_o) in parts.iter() {
                            // Check if the new chunk part is wholly contained in the
                            // old chunk part.
                            if *cp_o <= cp.offset as i64
                                && (cp.offset as i64 + cp.size as i64) <= *cp_end_o
                            {
                                *references.entry(cp.guid_num()).or_insert(0) -= 1;
                                let new_off = file_o + (cp.offset as i64 - *cp_o);
                                re_usable.entry(changed.clone()).or_default().insert(key, new_off);
                                analysis_res.reuse_size += cp.size as i64;
                                break;
                            }
                        }
                    }
                }
            }
        }

        let mut last_cache_size: i64 = 0;
        let mut current_cache_size: i64 = 0;
        // Set to determine whether a file is currently cached or not.
        let mut cached: HashSet<u128> = HashSet::new();
        // Using this secondary set is orders of magnitude faster than checking the deque.
        let mut chunks_in_dl_list: HashSet<u128> = HashSet::new();
        // This is just used to count all unique guids that have been cached.
        let mut dl_cache_guids: HashSet<u128> = HashSet::new();

        // Run through the list of files and create the download jobs, and also determine
        // the minimum runtime cache requirement by simulating adding/removing from the
        // cache during download.
        dlm_debug!("Creating filetasks and chunktasks...");
        for current_file in fmlist.iter() {
            // Skip unchanged and empty files.
            if mc.unchanged.contains(&current_file.filename) {
                continue;
            } else if !current_file.symlink_target.is_empty() {
                self.tasks.push_back(MgrTask::File(FileTask {
                    filename: current_file.filename.clone(),
                    flags: TaskFlags::CREATE_SYMLINK,
                    old_file: Some(current_file.symlink_target.clone()),
                }));
                continue;
            } else if current_file.chunk_parts.is_empty() {
                self.tasks.push_back(MgrTask::File(FileTask {
                    filename: current_file.filename.clone(),
                    flags: TaskFlags::CREATE_EMPTY_FILE,
                    old_file: None,
                }));
                continue;
            }

            let existing_chunks = re_usable.get(&current_file.filename);
            let mut chunk_tasks: Vec<ChunkTask> = Vec::new();
            let mut reused: usize = 0;

            for cp in current_file.chunk_parts.iter() {
                let mut ct = ChunkTask {
                    chunk_guid: cp.guid_num() as i64,
                    chunk_offset: cp.offset as i64,
                    chunk_size: cp.size as i64,
                    cleanup: false,
                    chunk_file: None,
                };

                // Re-use the chunk from the existing file if we can.
                let key = (cp.guid_num(), cp.offset, cp.size);
                let reused_offset = existing_chunks.and_then(|m| m.get(&key).copied());
                if let Some(new_offset) = reused_offset {
                    reused += 1;
                    ct.chunk_file = Some(current_file.filename.clone());
                    ct.chunk_offset = new_offset;
                } else {
                    // Add to the DL list if not already in it.
                    if !chunks_in_dl_list.contains(&cp.guid_num()) {
                        self.chunks_to_dl.lock().unwrap().push_back(cp.guid_num());
                        chunks_in_dl_list.insert(cp.guid_num());
                    }

                    // If the chunk has more than one use or is already in the cache,
                    // check if we need to add or remove it again.
                    let ref_count = references.entry(cp.guid_num()).or_insert(0);
                    if *ref_count > 1 || cached.contains(&cp.guid_num()) {
                        *ref_count -= 1;

                        // Delete from cache if no references left.
                        if *ref_count < 1 {
                            current_cache_size -= analysis_res.biggest_chunk;
                            cached.remove(&cp.guid_num());
                            ct.cleanup = true;
                        // Add to cache if not already cached.
                        } else if !cached.contains(&cp.guid_num()) {
                            dl_cache_guids.insert(cp.guid_num());
                            cached.insert(cp.guid_num());
                            current_cache_size += analysis_res.biggest_chunk;
                        }
                    } else {
                        ct.cleanup = true;
                    }
                }

                chunk_tasks.push(ct);
            }

            if reused > 0 {
                dlm_debug!(" + Reusing {} chunks from: {}", reused, current_file.filename);
                // Open the temporary file that will contain download + old file contents.
                self.tasks.push_back(MgrTask::File(FileTask {
                    filename: format!("{}.tmp", current_file.filename),
                    flags: TaskFlags::OPEN_FILE,
                    old_file: None,
                }));
                for ct in chunk_tasks.into_iter() {
                    self.tasks.push_back(MgrTask::Chunk(ct));
                }
                self.tasks.push_back(MgrTask::File(FileTask {
                    filename: format!("{}.tmp", current_file.filename),
                    flags: TaskFlags::CLOSE_FILE,
                    old_file: None,
                }));
                // Delete the old file and rename the temporary.
                self.tasks.push_back(MgrTask::File(FileTask {
                    filename: current_file.filename.clone(),
                    old_file: Some(format!("{}.tmp", current_file.filename)),
                    flags: TaskFlags::RENAME_FILE | TaskFlags::DELETE_FILE,
                }));
            } else {
                self.tasks.push_back(MgrTask::File(FileTask {
                    filename: current_file.filename.clone(),
                    flags: TaskFlags::OPEN_FILE,
                    old_file: None,
                }));
                for ct in chunk_tasks.into_iter() {
                    self.tasks.push_back(MgrTask::Chunk(ct));
                }
                self.tasks.push_back(MgrTask::File(FileTask {
                    filename: current_file.filename.clone(),
                    flags: TaskFlags::CLOSE_FILE,
                    old_file: None,
                }));
            }

            if current_file.executable() {
                self.tasks.push_back(MgrTask::File(FileTask {
                    filename: current_file.filename.clone(),
                    flags: TaskFlags::MAKE_EXECUTABLE,
                    old_file: None,
                }));
            }

            // Check if the runtime cache size has changed.
            if current_cache_size > last_cache_size {
                dlm_debug!(
                    " * New maximum cache size: {:.2} MiB",
                    current_cache_size as f64 / 1024.0 / 1024.0
                );
                last_cache_size = current_cache_size;
            }
        }

        dlm_debug!(
            "Final cache size requirement: {} MiB.",
            last_cache_size as f64 / 1024.0 / 1024.0
        );
        analysis_res.min_memory = last_cache_size + (1024 * 1024 * 32); // Padding, just to be safe.

        // Todo: implement on-disk caching to avoid this issue.
        if analysis_res.min_memory > self.max_shared_memory {
            let shared_mib = format!("{:.1} MiB", self.max_shared_memory as f64 / 1024.0 / 1024.0);
            let required_mib = format!("{:.1} MiB", analysis_res.min_memory as f64 / 1024.0 / 1024.0);
            let suggested_mib = (self.max_shared_memory as f64 / 1024.0 / 1024.0
                + (analysis_res.min_memory - self.max_shared_memory) as f64 / 1024.0 / 1024.0
                + 32.0)
                .round() as i64;

            let message = if processing_optimization {
                format!(
                    "Try running legendary with \"--enable-reordering --max-shared-memory {}\"",
                    suggested_mib
                )
            } else {
                format!(
                    "Try running legendary with \"--enable-reordering\" to reduce memory usage, or use \"--max-shared-memory {}\" to increase the limit.",
                    suggested_mib
                )
            };

            return Err(anyhow!(
                "Current shared memory cache is smaller than required: {} < {}. {}",
                shared_mib,
                required_mib,
                message
            ));
        }

        // Calculate the actual dl and patch write size.
        analysis_res.dl_size = cdl.elements.iter()
            .filter(|c| chunks_in_dl_list.contains(&c.guid_num()))
            .map(|c| c.file_size)
            .sum();
        analysis_res.uncompressed_dl_size = cdl.elements.iter()
            .filter(|c| chunks_in_dl_list.contains(&c.guid_num()))
            .map(|c| c.window_size as i64)
            .sum();

        // Add jobs to remove files.
        for fname in mc.removed.iter() {
            self.tasks.push_back(MgrTask::File(FileTask {
                filename: fname.clone(),
                flags: TaskFlags::DELETE_FILE,
                old_file: None,
            }));
        }
        for ft in additional_deletion_tasks.into_iter() {
            self.tasks.push_back(MgrTask::File(ft));
        }

        analysis_res.num_chunks_cache = dl_cache_guids.len() as i64;
        self.chunk_data_list = Some(cdl);
        // Snapshot the comparison after all filtering mutations; Python shares the
        // live object here.
        analysis_res.manifest_comparison = Some(mc.clone());
        self.analysis = Some(analysis_res.clone());

        Ok(analysis_res)
    }
}

/// Rust stand-in for Python threading.Condition: a mutex plus a condvar pair.
///
/// Python acquires the condition around wait/notify calls; here wait acquires the
/// mutex internally and notify needs no lock.
#[derive(Clone, Default)]
pub struct WaitCond {
    mtx: Arc<Mutex<()>>,
    cv: Arc<Condvar>,
}

impl WaitCond {
    /// Wait up to the given duration for a notification (Python Condition.wait with timeout).
    pub fn wait_timeout(&self, dur: Duration) {
        let guard = self.mtx.lock().unwrap_or_else(|e| e.into_inner());
        let _ = self.cv.wait_timeout(guard, dur);
    }

    /// Wake one waiter (Python Condition.notify).
    pub fn notify(&self) {
        self.cv.notify_one();
    }
}

impl DLManager {
    /// Feed chunks to the download workers until the queue drains or we stop.
    ///
    /// Python: download_job_manager(task_cond, shm_cond), a method on the shared
    /// object run in its own thread. This port takes the shared state as explicit
    /// owned/Arc parameters because Rust cannot share &mut self across threads.
    /// Deviation: Python workers all pull from one shared MPQueue; here the manager
    /// distributes round-robin over per-worker channels (an mpsc Receiver cannot be
    /// shared), and the unbounded channels make the Python queue-full timeout path
    /// degenerate into a disconnected-channel check only.
    #[allow(clippy::too_many_arguments)]
    pub fn download_job_manager(
        running: Arc<AtomicBool>,
        chunks_to_dl: Arc<Mutex<VecDeque<u128>>>,
        sms: Arc<Mutex<VecDeque<SharedMemorySegment>>>,
        active_tasks: Arc<AtomicI64>,
        max_workers: usize,
        base_url: String,
        mut chunk_data_list: CDL,
        dl_worker_queue: Vec<Sender<DlQueueItem>>,
        task_cond: Arc<WaitCond>,
        shm_cond: Arc<WaitCond>,
    ) {
        if dl_worker_queue.is_empty() {
            dlm_error!("download_job_manager: no download workers available");
            return;
        }
        let max_active = (max_workers as i64) * 2;
        let mut dl_rr: usize = 0;

        'outer: while running.load(Ordering::Relaxed) {
            if chunks_to_dl.lock().unwrap().is_empty() {
                break 'outer;
            }
            let mut no_shm = false;
            // Python inner while/else: the else body runs when the inner loop ends
            // because its condition went false, not when it breaks.
            let mut inner_finished = false;
            loop {
                if active_tasks.load(Ordering::Relaxed) >= max_active
                    || chunks_to_dl.lock().unwrap().is_empty()
                {
                    inner_finished = true;
                    break;
                }
                // Python: sms = self.sms.popleft(); IndexError means no free cache.
                let Some(sms_seg) = sms.lock().unwrap().pop_front() else {
                    no_shm = true;
                    break;
                };
                let Some(c_guid) = chunks_to_dl.lock().unwrap().pop_front() else {
                    inner_finished = true;
                    break;
                };
                let chunk = match chunk_data_list.get_chunk_by_guid_num(c_guid) {
                    Ok(c) => c,
                    Err(e) => {
                        // Python raises KeyError here and kills the thread; requeue.
                        dlm_error!("Failed to look up chunk {}: {:?}", c_guid, e);
                        chunks_to_dl.lock().unwrap().push_front(c_guid);
                        break;
                    }
                };
                dlm_debug!(
                    "Adding {} (active: {})",
                    chunk.guid_num(),
                    active_tasks.load(Ordering::Relaxed)
                );
                let url = format!("{}/{}", base_url, chunk.path());
                let task = DownloaderTask {
                    url,
                    chunk_guid: c_guid as i64,
                    shm: sms_seg,
                };
                let mut sent = false;
                let n = dl_worker_queue.len();
                for i in 0..n {
                    let idx = (dl_rr + i) % n;
                    if dl_worker_queue[idx].send(DlQueueItem::Task(task.clone())).is_ok() {
                        dl_rr = (idx + 1) % n;
                        sent = true;
                        break;
                    }
                }
                if !sent {
                    dlm_warn!("Failed to add to download queue: all worker channels are gone");
                    chunks_to_dl.lock().unwrap().push_front(c_guid);
                    break;
                }
                active_tasks.fetch_add(1, Ordering::Relaxed);
            }
            if inner_finished {
                // Active tasks limit hit, so wait for tasks to finish.
                dlm_debug!("Waiting for download tasks to complete..");
                task_cond.wait_timeout(Duration::from_secs(1));
                continue 'outer;
            }
            if no_shm {
                // If we broke we ran out of shared memory, so wait for that.
                dlm_debug!("Waiting for more shared memory...");
                shm_cond.wait_timeout(Duration::from_secs(1));
            }
        }
        dlm_debug!("Download Job Manager quitting...");
    }
}

impl DLManager {
    /// Consume download results and turn them into writer tasks.
    ///
    /// Python: dl_results_handler(task_cond), a method on the shared object run in
    /// its own thread. This port takes owned/Arc state (Rust cannot share &mut self
    /// across threads). Deviations: Python pops the first task directly and lets an
    /// IndexError kill the thread; this version exits cleanly. Python result objects
    /// are DownloaderTask subclasses resubmitted as-is; this version rebuilds a
    /// DownloaderTask from the result fields.
    #[allow(clippy::too_many_arguments)]
    pub fn dl_results_handler(
        running: Arc<AtomicBool>,
        mut tasks: VecDeque<MgrTask>,
        dl_result_q: Receiver<DownloaderTaskResult>,
        writer_queue: Vec<Sender<FileQueueItem>>,
        dl_worker_queue: Vec<Sender<DlQueueItem>>,
        chunks_to_dl: Arc<Mutex<VecDeque<u128>>>,
        active_tasks: Arc<AtomicI64>,
        bytes_downloaded: Arc<AtomicI64>,
        bytes_decompressed: Arc<AtomicI64>,
        task_cond: Arc<WaitCond>,
    ) {
        if writer_queue.is_empty() {
            dlm_error!("dl_results_handler: no file workers available");
            return;
        }
        // Chunks that are downloaded and waiting to be written to a file.
        let mut in_buffer: HashMap<i64, DownloaderTaskResult> = HashMap::new();
        let mut task: Option<MgrTask> = tasks.pop_front();
        let mut current_file = String::new();
        let mut writer_rr: usize = 0;
        let mut dl_rr: usize = 0;

        'outer: while task.is_some() && running.load(Ordering::Relaxed) {
            // Python: if isinstance(task, FileTask)
            if matches!(task, Some(MgrTask::File(_))) {
                let Some(MgrTask::File(ft)) = task.take() else {
                    break 'outer;
                };
                // Python: WriterTask(**task.__dict__) - FileTask only carries
                // filename/flags/old_file, the rest default.
                let wt = WriterTask {
                    filename: ft.filename.clone(),
                    flags: ft.flags,
                    old_file: ft.old_file.clone(),
                    ..Default::default()
                };
                let mut sent = false;
                let n = writer_queue.len();
                for i in 0..n {
                    let idx = (writer_rr + i) % n;
                    if writer_queue[idx].send(FileQueueItem::Task(wt.clone())).is_ok() {
                        writer_rr = (idx + 1) % n;
                        sent = true;
                        break;
                    }
                }
                if !sent {
                    // Python: queue full -> push back and retry immediately.
                    tasks.push_front(MgrTask::File(ft));
                    dlm_warn!("Adding to queue failed: all writer channels are gone");
                    continue 'outer;
                }
                if ft.flags.contains(TaskFlags::OPEN_FILE) {
                    current_file = ft.filename;
                }
                match tasks.pop_front() {
                    Some(t) => {
                        task = Some(t);
                    }
                    None => break 'outer, // Python: IndexError -> finished
                }
                continue 'outer;
            }

            // Python: task is a ChunkTask here.
            let mut do_blocking = true;
            'inner: loop {
                let (guid, has_chunk_file) = match task.as_ref() {
                    Some(MgrTask::Chunk(c)) => (c.chunk_guid, c.chunk_file.is_some()),
                    _ => break 'inner,
                };
                // Python: while (task.chunk_guid in in_buffer) or task.chunk_file:
                let waiting = in_buffer.contains_key(&guid) || has_chunk_file;
                if !waiting {
                    do_blocking = true;
                    break 'inner;
                }
                let Some(MgrTask::Chunk(ct)) = task.as_ref() else {
                    break 'inner;
                };
                // Chunks reused from an old file read from disk instead of the buffer.
                let res_shm = if has_chunk_file {
                    None
                } else {
                    in_buffer.get(&guid).map(|r| r.shm.clone())
                };
                let flags = if ct.cleanup {
                    TaskFlags::RELEASE_MEMORY
                } else {
                    TaskFlags::NONE
                };
                let wt = WriterTask {
                    filename: current_file.clone(),
                    flags,
                    chunk_offset: ct.chunk_offset,
                    chunk_size: ct.chunk_size,
                    chunk_guid: Some(ct.chunk_guid),
                    shared_memory: res_shm,
                    old_file: ct.chunk_file.clone(),
                    cache_file: None,
                    ..Default::default()
                };
                dlm_debug!("Adding {} to writer queue", ct.chunk_guid);
                let mut sent = false;
                let n = writer_queue.len();
                for i in 0..n {
                    let idx = (writer_rr + i) % n;
                    if writer_queue[idx].send(FileQueueItem::Task(wt.clone())).is_ok() {
                        writer_rr = (idx + 1) % n;
                        sent = true;
                        break;
                    }
                }
                if !sent {
                    dlm_warn!("Adding to queue failed: all writer channels are gone");
                    do_blocking = false;
                    break 'inner;
                }
                if ct.cleanup && ct.chunk_file.is_none() {
                    in_buffer.remove(&ct.chunk_guid);
                }
                match tasks.pop_front() {
                    Some(t @ MgrTask::File(_)) => {
                        task = Some(t);
                        do_blocking = false;
                        break 'inner;
                    }
                    Some(t) => {
                        task = Some(t);
                    }
                    None => {
                        task = None;
                        do_blocking = false;
                        break 'inner;
                    }
                }
            }
            if do_blocking {
                // Python while/else: only reached when the inner loop ended because
                // the chunk is neither buffered nor reusable.
                match dl_result_q.recv_timeout(Duration::from_secs(1)) {
                    Ok(res) => {
                        active_tasks.fetch_sub(1, Ordering::Relaxed);
                        task_cond.notify();
                        if res.success {
                            dlm_debug!(
                                "Download for {} succeeded, adding to in_buffer...",
                                res.chunk_guid
                            );
                            in_buffer.insert(res.chunk_guid, res.clone());
                            // Python assumes both sizes are set; treat None as 0.
                            if let Some(n) = res.size_downloaded {
                                bytes_downloaded.fetch_add(n, Ordering::Relaxed);
                            }
                            if let Some(n) = res.size_decompressed {
                                bytes_decompressed.fetch_add(n, Ordering::Relaxed);
                            }
                        } else {
                            dlm_error!("Download for {} failed, retrying...", res.chunk_guid);
                            // Python resubmits the result (a task subclass); rebuild it.
                            let retry = DownloaderTask {
                                url: res.url.clone(),
                                chunk_guid: res.chunk_guid,
                                shm: res.shm.clone(),
                            };
                            let mut sent = false;
                            let n = dl_worker_queue.len();
                            for i in 0..n {
                                let idx = (dl_rr + i) % n;
                                if dl_worker_queue[idx]
                                    .send(DlQueueItem::Task(retry.clone()))
                                    .is_ok()
                                {
                                    dl_rr = (idx + 1) % n;
                                    sent = true;
                                    break;
                                }
                            }
                            if sent {
                                active_tasks.fetch_add(1, Ordering::Relaxed);
                            } else {
                                dlm_warn!("Failed adding retry task to queue!");
                                // If this failed for whatever reason, put the chunk at
                                // the front of the DL list.
                                chunks_to_dl
                                    .lock()
                                    .unwrap()
                                    .push_front(res.chunk_guid as u128);
                            }
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => {
                        // Python would spin on warnings here; stop the handler.
                        dlm_warn!("Unhandled exception when trying to read download result queue: disconnected");
                        break 'outer;
                    }
                }
            }
        }
        dlm_debug!("Download result handler quitting...");
    }
}

impl DLManager {
    /// Consume file-writer results, updating resume data and shared memory.
    ///
    /// Python: fw_results_handler(shm_cond), a method on the shared object run in
    /// its own thread; takes owned/Arc state here for the same thread-safety
    /// reasons as download_job_manager. Deviation: Python log.fatal maps to
    /// dlm_error (the log crate has no fatal level), and a Python KeyError on a
    /// missing resume hash is turned into a warning like the generic except does.
    #[allow(clippy::too_many_arguments)]
    pub fn fw_results_handler(
        running: Arc<AtomicBool>,
        mut writer_result_q: Receiver<FileQueueOutput>,
        mut sms: Arc<Mutex<VecDeque<SharedMemorySegment>>>,
        shm_cond: Arc<WaitCond>,
        resume_file: Option<PathBuf>,
        hash_map: HashMap<String, String>,
        num_tasks_processed_since_last: Arc<AtomicI64>,
        bytes_written_since_last: Arc<AtomicI64>,
        bytes_read_since_last: Arc<AtomicI64>,
        num_processed_since_last: Arc<AtomicI64>,
    ) {
        while running.load(Ordering::Relaxed) {
            match writer_result_q.recv_timeout(Duration::from_secs_f64(1.0)) {
                Ok(FileQueueOutput::Terminate(_)) => {
                    dlm_debug!("Got termination command in FW result handler");
                    break;
                }
                Ok(FileQueueOutput::Result(mut res)) => {
                    num_tasks_processed_since_last.fetch_add(1, Ordering::Relaxed);

                    if res.flags.contains(TaskFlags::CLOSE_FILE) {
                        if let Some(resume_file) = resume_file.as_ref() {
                            if res.success {
                                if res.filename.ends_with(".tmp") {
                                    let cut = res.filename.len() - 4;
                                    res.filename = res.filename[..cut].to_string();
                                }
                                if let Some(file_hash) = hash_map.get(&res.filename) {
                                    // Write the last completed file to the super simple
                                    // resume file (Python opens it in append mode).
                                    use std::io::Write;
                                    let append_res: Result<()> = (|| {
                                        let mut rf = std::fs::OpenOptions::new()
                                            .create(true)
                                            .append(true)
                                            .open(resume_file)?;
                                        writeln!(rf, "{}:{}", file_hash, res.filename)?;
                                        Ok(())
                                    })();
                                    if let Err(e) = append_res {
                                        dlm_warn!("Exception when trying to write resume file: {:?}", e);
                                    }
                                } else {
                                    dlm_warn!(
                                        "Exception when trying to read writer result queue: no hash known for {}",
                                        res.filename
                                    );
                                }
                            }
                        }
                    }

                    if !res.success {
                        // Todo: kill the installation process or at least skip the file
                        // and mark it as failed.
                        dlm_error!("Writing for {} failed!", res.filename);
                    }
                    if res.flags.contains(TaskFlags::RELEASE_MEMORY) {
                        if let Some(seg) = res.shared_memory.clone() {
                            sms.lock().unwrap().push_front(seg);
                        }
                        shm_cond.notify();
                    }
                    if res.chunk_guid.is_some() {
                        bytes_written_since_last.fetch_add(res.size, Ordering::Relaxed);
                        // If there is no shared memory we must have read from disk.
                        if res.shared_memory.is_none() {
                            bytes_read_since_last.fetch_add(res.size, Ordering::Relaxed);
                        }
                        num_processed_since_last.fetch_add(1, Ordering::Relaxed);
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    // Python spins on warnings here; stop the handler instead.
                    dlm_warn!("Exception when trying to read writer result queue: disconnected");
                    break;
                }
            }
        }
        dlm_debug!("Writer result handler quitting...");
    }
}

impl DLManager {
    /// Create shared memory, spawn the workers and handler threads, run the
    /// progress loop, then shut everything down. Port of Python run_real().
    ///
    /// Deviations: the POSIX SharedMemory becomes an owned zero-filled buffer
    /// behind Arc/Mutex (there is no close/unlink step); Python process joins and
    /// terminate() calls map to JoinHandle::join, because Rust threads have no
    /// timed join and cannot be force-killed; the final exit(0) becomes Ok(()).
    pub fn run_real(&mut self) -> Result<()> {
        let analysis = match self.analysis.as_ref() {
            Some(a) => a.clone(),
            None => return Err(anyhow!("Did not run analysis before trying to run download!")),
        };

        // Python: SharedMemory(create=True, size=self.max_shared_memory)
        let shm: ShmBuffer = Arc::new(Mutex::new(vec![0u8; self.max_shared_memory as usize]));
        self.shared_memory = Some(shm.clone());
        dlm_debug!(
            "Created shared memory of size: {:.2} MiB",
            self.max_shared_memory as f64 / 1024.0 / 1024.0
        );

        // Create the shared memory segments and add them to their respective pools.
        let biggest_chunk = analysis.biggest_chunk;
        if biggest_chunk <= 0 {
            // Python raises ZeroDivisionError here; fail gracefully instead.
            return Err(anyhow!("Analysis has no valid biggest_chunk; run analysis first"));
        }
        let num_segments = (self.max_shared_memory / biggest_chunk) as usize;
        {
            let mut sms = self.sms.lock().unwrap();
            for i in 0..num_segments {
                let offset = i as i64 * biggest_chunk;
                sms.push_back(SharedMemorySegment {
                    offset,
                    end: offset + biggest_chunk,
                });
            }
        }
        dlm_debug!("Created {} shared memory segments.", num_segments);

        // Create the queues. Python MPQueue(-1) becomes per-worker task channels
        // plus one result channel each.
        let (dl_result_tx, dl_result_rx) = mpsc::channel::<DownloaderTaskResult>();
        let (fw_result_tx, fw_result_rx) = mpsc::channel::<FileQueueOutput>();
        self.dl_result_q = Some(dl_result_rx);
        self.writer_result_q = Some(fw_result_rx);

        dlm_info!("Starting download workers...");
        for i in 0..self.max_workers {
            let bind_addr = if self.bind_ips.is_empty() {
                None
            } else {
                Some(self.bind_ips[i % self.bind_ips.len()].clone())
            };
            let (tx, rx) = mpsc::channel::<DlQueueItem>();
            self.dl_worker_queue.push(tx);
            let name = format!("DLWorker {}", i + 1);
            // Python workers use the default max_retries=7.
            let worker = DLWorker::new(
                &name,
                rx,
                dl_result_tx.clone(),
                shm.clone(),
                7,
                self.dl_timeout,
                bind_addr,
                Some(self.manifest_secrets.clone()),
            );
            let handle = std::thread::Builder::new()
                .name(name)
                .spawn(move || worker.run())
                .map_err(|e| anyhow!("failed to spawn download worker: {}", e))?;
            self.children.push(handle);
        }

        dlm_info!("Starting file writing worker...");
        let (tx, rx) = mpsc::channel::<FileQueueItem>();
        self.writer_queue.push(tx);
        let file_worker = FileWorker::new(
            rx,
            fw_result_tx.clone(),
            self.dl_dir.clone(),
            shm.clone(),
            Some(self.cache_dir.clone()),
            self.case_insensitive,
        );
        let handle = std::thread::Builder::new()
            .name("FileWorker".to_string())
            .spawn(move || file_worker.run())
            .map_err(|e| anyhow!("failed to spawn file worker: {}", e))?;
        self.children.push(handle);

        let num_chunk_tasks = self
            .tasks
            .iter()
            .filter(|t| matches!(t, MgrTask::Chunk(_)))
            .count() as i64;
        let num_dl_tasks = self.chunks_to_dl.lock().unwrap().len() as i64;
        let num_tasks = self.tasks.len() as i64;
        let num_shared_memory_segments = self.sms.lock().unwrap().len() as i64;
        dlm_debug!(
            "Chunks to download: {}, File tasks: {}, Chunk tasks: {}",
            num_dl_tasks, num_tasks, num_chunk_tasks
        );

        // Active downloader tasks.
        self.active_tasks.store(0, Ordering::Relaxed);
        let mut processed_chunks: i64 = 0;
        let mut processed_tasks: i64 = 0;
        let mut total_dl: i64 = 0;
        let mut total_write: i64 = 0;

        // Synchronization conditions.
        let shm_cond = Arc::new(WaitCond::default());
        let task_cond = Arc::new(WaitCond::default());

        // Start threads. Python passes the shared object implicitly; this port
        // moves or clones the state each handler needs.
        let s_time = Instant::now();
        let handle = std::thread::Builder::new()
            .name("DownloadJobManager".to_string())
            .spawn({
                let running = self.running.clone();
                let chunks_to_dl = self.chunks_to_dl.clone();
                let sms = self.sms.clone();
                let active_tasks = self.active_tasks.clone();
                let max_workers = self.max_workers;
                let base_url = self.base_url.clone();
                let chunk_data_list = self.chunk_data_list.clone().unwrap_or_default();
                let dl_worker_queue = self.dl_worker_queue.clone();
                let task_cond = task_cond.clone();
                let shm_cond = shm_cond.clone();
                move || {
                    DLManager::download_job_manager(
                        running,
                        chunks_to_dl,
                        sms,
                        active_tasks,
                        max_workers,
                        base_url,
                        chunk_data_list,
                        dl_worker_queue,
                        task_cond,
                        shm_cond,
                    );
                }
            })
            .map_err(|e| anyhow!("failed to spawn download job manager: {}", e))?;
        self.threads.push(handle);

        // The download results handler owns the task deque for the rest of the run.
        let tasks = std::mem::take(&mut self.tasks);
        let dl_result_q = self
            .dl_result_q
            .take()
            .expect("dl_result_q set above");
        let handle = std::thread::Builder::new()
            .name("DownloadResults".to_string())
            .spawn({
                let running = self.running.clone();
                let writer_queue = self.writer_queue.clone();
                let dl_worker_queue = self.dl_worker_queue.clone();
                let chunks_to_dl = self.chunks_to_dl.clone();
                let active_tasks = self.active_tasks.clone();
                let bytes_downloaded = self.bytes_downloaded_since_last.clone();
                let bytes_decompressed = self.bytes_decompressed_since_last.clone();
                let task_cond = task_cond.clone();
                move || {
                    DLManager::dl_results_handler(
                        running,
                        tasks,
                        dl_result_q,
                        writer_queue,
                        dl_worker_queue,
                        chunks_to_dl,
                        active_tasks,
                        bytes_downloaded,
                        bytes_decompressed,
                        task_cond,
                    );
                }
            })
            .map_err(|e| anyhow!("failed to spawn download results handler: {}", e))?;
        self.threads.push(handle);

        let writer_result_q = self
            .writer_result_q
            .take()
            .expect("writer_result_q set above");
        let handle = std::thread::Builder::new()
            .name("FileResults".to_string())
            .spawn({
                let running = self.running.clone();
                let sms = self.sms.clone();
                let shm_cond = shm_cond.clone();
                let resume_file = self.resume_file.clone();
                let hash_map = self.hash_map.clone();
                let num_tasks_processed = self.num_tasks_processed_since_last.clone();
                let bytes_written = self.bytes_written_since_last.clone();
                let bytes_read = self.bytes_read_since_last.clone();
                let num_processed = self.num_processed_since_last.clone();
                move || {
                    DLManager::fw_results_handler(
                        running,
                        writer_result_q,
                        sms,
                        shm_cond,
                        resume_file,
                        hash_map,
                        num_tasks_processed,
                        bytes_written,
                        bytes_read,
                        num_processed,
                    );
                }
            })
            .map_err(|e| anyhow!("failed to spawn writer results handler: {}", e))?;
        self.threads.push(handle);

        let mut last_update = Instant::now();

        while processed_tasks < num_tasks {
            let delta = last_update.elapsed().as_secs_f64();
            if delta == 0.0 {
                std::thread::sleep(Duration::from_secs_f64(self.update_interval));
                continue;
            }

            // Update all the things.
            processed_chunks += self.num_processed_since_last.load(Ordering::Relaxed);
            processed_tasks += self.num_tasks_processed_since_last.load(Ordering::Relaxed);

            total_dl += self.bytes_downloaded_since_last.load(Ordering::Relaxed);
            total_write += self.bytes_written_since_last.load(Ordering::Relaxed);

            let dl_speed = self.bytes_downloaded_since_last.load(Ordering::Relaxed) as f64 / delta;
            let dl_unc_speed = self.bytes_decompressed_since_last.load(Ordering::Relaxed) as f64 / delta;
            let w_speed = self.bytes_written_since_last.load(Ordering::Relaxed) as f64 / delta;
            let r_speed = self.bytes_read_since_last.load(Ordering::Relaxed) as f64 / delta;

            // Set the temporary counters to 0.
            self.bytes_read_since_last.store(0, Ordering::Relaxed);
            self.bytes_written_since_last.store(0, Ordering::Relaxed);
            self.bytes_downloaded_since_last.store(0, Ordering::Relaxed);
            self.num_processed_since_last.store(0, Ordering::Relaxed);
            self.bytes_decompressed_since_last.store(0, Ordering::Relaxed);
            self.num_tasks_processed_since_last.store(0, Ordering::Relaxed);
            last_update = Instant::now();

            // Python divides by num_chunk_tasks unguarded (ZeroDivisionError on an
            // all-file manifest); report 100 percent instead.
            let perc = if num_chunk_tasks > 0 {
                (processed_chunks as f64 / num_chunk_tasks as f64) * 100.0
            } else {
                100.0
            };
            let runtime = s_time.elapsed().as_secs_f64();
            let total_avail = self.sms.lock().unwrap().len() as i64;
            let total_used =
                (num_shared_memory_segments - total_avail) as f64
                    * (biggest_chunk as f64 / 1024.0 / 1024.0);

            let mut hours = 0i64;
            let mut minutes = 0i64;
            let mut seconds = 0i64;
            let mut rt_hours = 0i64;
            let mut rt_minutes = 0i64;
            let mut rt_seconds = 0i64;
            if runtime > 0.0 && processed_chunks > 0 {
                let average_speed = processed_chunks as f64 / runtime;
                let mut estimate = (num_chunk_tasks - processed_chunks) as f64 / average_speed;
                hours = (estimate / 3600.0).floor() as i64;
                estimate %= 3600.0;
                minutes = (estimate / 60.0).floor() as i64;
                seconds = (estimate % 60.0).floor() as i64;

                rt_hours = (runtime / 3600.0).floor() as i64;
                let rt_rem = runtime % 3600.0;
                rt_minutes = (rt_rem / 60.0).floor() as i64;
                rt_seconds = (rt_rem % 60.0).floor() as i64;
            }

            dlm_info!(
                "= Progress: {:.2}% ({}/{}), Running for {:02}:{:02}:{:02}, ETA: {:02}:{:02}:{:02}",
                perc,
                processed_chunks,
                num_chunk_tasks,
                rt_hours,
                rt_minutes,
                rt_seconds,
                hours,
                minutes,
                seconds
            );
            dlm_info!(
                " - Downloaded: {:.2} MiB, Written: {:.2} MiB",
                total_dl as f64 / 1024.0 / 1024.0,
                total_write as f64 / 1024.0 / 1024.0
            );
            dlm_info!(
                " - Cache usage: {:.2} MiB, active tasks: {}",
                total_used,
                self.active_tasks.load(Ordering::Relaxed)
            );
            dlm_info!(
                " + Download\t- {:.2} MiB/s (raw) / {:.2} MiB/s (decompressed)",
                dl_speed / 1024.0 / 1024.0,
                dl_unc_speed / 1024.0 / 1024.0
            );
            dlm_info!(
                " + Disk\t- {:.2} MiB/s (write) / {:.2} MiB/s (read)",
                w_speed / 1024.0 / 1024.0,
                r_speed / 1024.0 / 1024.0
            );

            // Send a status update back to the instantiator (if a queue exists).
            if let Some(sq) = self.status_queue.as_ref() {
                let update = UIUpdate {
                    progress: perc,
                    download_speed: dl_unc_speed,
                    write_speed: w_speed,
                    read_speed: r_speed,
                    memory_usage: total_used * 1024.0 * 1024.0,
                    current_filename: None,
                };
                if sq.send(update).is_err() {
                    dlm_warn!("Failed to send status update to queue: disconnected");
                }
            }

            std::thread::sleep(Duration::from_secs_f64(self.update_interval));
        }

        // Send termination tasks: one per download worker channel and one for the
        // file worker. The file worker forwards its terminate task to the result
        // queue so the writer-result handler exits as well.
        for sender in self.dl_worker_queue.iter() {
            let _ = sender.send(DlQueueItem::Terminate(TerminateWorkerTask));
        }

        dlm_info!("Waiting for installation to finish...");
        for sender in self.writer_queue.iter() {
            let _ = sender.send(FileQueueItem::Terminate(TerminateWorkerTask));
        }

        // Python joins the writer process with a 10 s timeout and force-terminates
        // stuck children. Rust threads cannot be force-killed and JoinHandle has no
        // timed join, so join unconditionally; workers exit on the terminate tasks
        // or on channel disconnect.
        for handle in self.children.drain(..) {
            let _ = handle.join();
        }

        // Make sure all the handler threads are dead.
        for handle in self.threads.drain(..) {
            let _ = handle.join();
        }

        // Clean up the resume file.
        if let Some(resume_file) = self.resume_file.as_ref() {
            if let Err(e) = std::fs::remove_file(resume_file) {
                dlm_warn!("Failed to remove resume file: {:?}", e);
            }
        }

        // Close up the shared memory. Rust has no POSIX shm to unlink; the buffer
        // is freed once the last Arc clone drops.
        self.shared_memory = None;

        dlm_info!("All done! Download manager quitting...");
        // Python calls exit(0) here because DLManager is its own process; the Rust
        // port simply returns and lets the caller decide how to exit.
        Ok(())
    }

    /// Entry point mirroring the Python Process.run: verify analysis, then run the
    /// real download loop.
    ///
    /// Deviations: Python configures the root logger with a QueueHandler here and
    /// catches KeyboardInterrupt to shut threads down gracefully. This port relies
    /// on application-level log setup and has no signal hook; callers can set
    /// running = false to request a shutdown.
    pub fn run(&mut self) -> Result<()> {
        if self.analysis.is_none() {
            return Err(anyhow!("Did not run analysis before trying to run download!"));
        }
        dlm_info!(
            "Download Manager running with process-id: {}",
            std::process::id()
        );
        self.run_real()
    }
}

//! Rust port of legendary/downloader/mp/workers.py (DLWorker and FileWorker).
//!
//! Python runs both workers as multiprocessing.Process instances talking over
//! queues plus a named SharedMemory segment. This rewrite runs them as plain
//! threads in one address space: the queues become std::sync::mpsc channels
//! and the shared segment becomes an Arc<Mutex<Vec<u8>>> buffer (ShmBuffer)
//! that the manager allocates once and hands to every worker.
//!
//! Intentional deviations from Python:
//! - No logging queue: the log crate replaces the QueueHandler plumbing.
//! - BindingHTTPAdapter cannot bind a source address (reqwest limitation);
//!   the address is recorded but never applied to the client.
//! - A failed download job produces exactly one failure result. Python emits
//!   two due to a fall-through; this port does not duplicate results.
//! - Chunk decode failures are not retried, matching Python where the
//!   exception escapes the retry loop.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use log::{debug, error, info, warn};
use reqwest::blocking::Client;
use reqwest::StatusCode;

use crate::lfs::wine_helpers::case_insensitive_file_search;
use crate::models::chunk::Chunk;
use crate::models::downloading::{
    DownloaderTask, DownloaderTaskResult, TaskFlags, TerminateWorkerTask, WriterTask,
    WriterTaskResult,
};

/// Shared download buffer used by both workers.
///
/// Python attaches to a named SharedMemory; threads share one address space,
/// so the manager creates this buffer once and clones the Arc into each
/// worker. Offsets come from per-task SharedMemorySegment values.
pub type ShmBuffer = Arc<Mutex<Vec<u8>>>;

/// Message accepted by the DLWorker task queue.
pub enum DlQueueItem {
    Task(DownloaderTask),
    Terminate(TerminateWorkerTask),
}

/// Message accepted by the FileWorker task queue.
pub enum FileQueueItem {
    Task(WriterTask),
    Terminate(TerminateWorkerTask),
}

/// Message emitted by the FileWorker result queue. Python puts plain
/// WriterTaskResult plus TerminateWorkerTask on one queue, so the two are
/// wrapped here.
pub enum FileQueueOutput {
    Result(WriterTaskResult),
    Terminate(TerminateWorkerTask),
}

/// Rust port of the Python BindingHTTPAdapter (a requests HTTPAdapter that
/// binds a source address).
///
/// DEVIATION: reqwest/hyper offers no source-address binding, so this type
/// only records the address. It exists so managers can pass bind_addr
/// through unchanged; init_poolmanager is a documented no-op.
pub struct BindingHTTPAdapter {
    pub addr: String,
}

impl BindingHTTPAdapter {
    pub fn new(addr: impl Into<String>) -> Self {
        Self { addr: addr.into() }
    }

    /// No-op in this port: reqwest cannot bind a local source address.
    pub fn init_poolmanager(&self) {
        debug!(
            "BindingHTTPAdapter: source binding to {} requested but ignored (reqwest cannot bind source addresses)",
            self.addr
        );
    }
}

/// Run f with the shared buffer locked, recovering from a poisoned lock.
fn with_shm_lock<R>(shm: &ShmBuffer, f: impl FnOnce(&mut Vec<u8>) -> R) -> R {
    let mut guard = match shm.lock() {
        Ok(g) => g,
        Err(err) => {
            error!("Shared memory lock poisoned, recovering: {:?}", err);
            err.into_inner()
        }
    };
    f(&mut guard)
}

/// Build a DownloaderTaskResult from a job plus outcome fields.
fn dl_result(
    job: &DownloaderTask,
    success: bool,
    size_downloaded: Option<i64>,
    size_decompressed: Option<i64>,
) -> DownloaderTaskResult {
    DownloaderTaskResult {
        url: job.url.clone(),
        chunk_guid: job.chunk_guid,
        shm: job.shm.clone(),
        success,
        size_downloaded,
        size_decompressed,
    }
}

/// Download worker: fetches chunks over HTTP and copies them into shared
/// memory. Port of the Python DLWorker (a multiprocessing.Process).
pub struct DLWorker {
    name: String,
    q: Receiver<DlQueueItem>,
    o_q: Sender<DownloaderTaskResult>,
    shm: ShmBuffer,
    max_retries: usize,
    dl_timeout: Duration,
    bind_addr: Option<BindingHTTPAdapter>,
    secrets: HashMap<String, String>,
    client: Client,
}

impl DLWorker {
    /// Mirrors the Python constructor: name, task queue, result queue,
    /// shared buffer, retry budget, per-request timeout in seconds, optional
    /// bind address, optional decryption secrets. Python defaults are
    /// max_retries=7 and dl_timeout=10; pass those values explicitly here.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        name: &str,
        queue: Receiver<DlQueueItem>,
        out_queue: Sender<DownloaderTaskResult>,
        shm: ShmBuffer,
        max_retries: usize,
        dl_timeout_secs: f64,
        bind_addr: Option<String>,
        secrets: Option<HashMap<String, String>>,
    ) -> Self {
        let user_agent = "EpicGamesLauncher/11.0.1-14907503+++Portal+Release-Live Windows/10.0.19041.1.256.64bit";
        let client = Client::builder()
            .user_agent(user_agent)
            .build()
            .expect("failed to build reqwest client for DLWorker");
        let bind = bind_addr.map(|addr| BindingHTTPAdapter::new(addr));
        if let Some(adapter) = &bind {
            adapter.init_poolmanager();
        }
        let dl_timeout = if dl_timeout_secs > 0.0 {
            Duration::from_secs_f64(dl_timeout_secs)
        } else {
            Duration::from_secs(10)
        };
        Self {
            name: name.to_string(),
            q: queue,
            o_q: out_queue,
            shm,
            max_retries,
            dl_timeout,
            bind_addr: bind,
            secrets: secrets.unwrap_or_default(),
            client,
        }
    }

    /// Worker loop: consumes jobs until a TerminateWorkerTask arrives or the
    /// task queue disconnects. Spawn with thread::spawn; the manager owns
    /// shutdown ordering.
    pub fn run(&self) {
        debug!("Download worker {} reporting for duty!", self.name);
        let mut empty = false;
        loop {
            let job = match self.q.recv_timeout(Duration::from_secs(10)) {
                Ok(DlQueueItem::Task(task)) => {
                    empty = false;
                    task
                }
                Ok(DlQueueItem::Terminate(_)) => {
                    debug!("Worker received termination signal, shutting down...");
                    break;
                }
                Err(RecvTimeoutError::Timeout) => {
                    if !empty {
                        debug!("Queue empty, waiting for more...");
                    }
                    empty = true;
                    continue;
                }
                Err(RecvTimeoutError::Disconnected) => break,
            };
            self.process_job(&job);
        }
    }

    fn process_job(&self, job: &DownloaderTask) {
        let mut tries: usize = 0;
        let mut compressed: i64 = 0;
        let mut chunk: Option<Chunk> = None;

        while tries < self.max_retries {
            // Retry once immediately, otherwise back off exponentially.
            if tries > 1 {
                let sleep_time: u64 = 1u64 << (tries - 1);
                info!("Sleeping {} seconds before retrying.", sleep_time);
                thread::sleep(Duration::from_secs(sleep_time));
            }
            tries += 1;

            debug!("Downloading {}", job.url);
            match self.client.get(&job.url).timeout(self.dl_timeout).send() {
                Ok(resp) => {
                    if resp.status() != StatusCode::OK {
                        warn!(
                            "Chunk download for {} failed: status {}, retrying...",
                            job.chunk_guid,
                            resp.status()
                        );
                        continue;
                    }
                    match resp.bytes() {
                        Ok(bytes) => match Chunk::read_buffer(&bytes, &self.secrets) {
                            Ok(decoded) => {
                                compressed = bytes.len() as i64;
                                chunk = Some(decoded);
                                break;
                            }
                            Err(err) => {
                                // Python lets this exception escape the retry loop,
                                // so a decode failure is never retried.
                                error!(
                                    "Chunk decode for {} failed with: {:?}, fetching next one...",
                                    job.chunk_guid, err
                                );
                                let _ = self.o_q.send(dl_result(job, false, None, None));
                                return;
                            }
                        },
                        Err(err) => {
                            warn!(
                                "Chunk download for {} failed with: ({:?}), retrying...",
                                job.chunk_guid, err
                            );
                            continue;
                        }
                    }
                }
                Err(err) => {
                    warn!(
                        "Chunk download for {} failed with: ({:?}), retrying...",
                        job.chunk_guid, err
                    );
                    continue;
                }
            }
        }

        let mut chunk = match chunk {
            Some(chunk) => chunk,
            None => {
                error!(
                    "Job for {} failed with: max retries reached, fetching next one...",
                    job.chunk_guid
                );
                let _ = self.o_q.send(dl_result(job, false, None, None));
                return;
            }
        };

        let data = match chunk.data() {
            Ok(data) => data,
            Err(err) => {
                warn!(
                    "Job for {} failed with: {:?}, fetching next one...",
                    job.chunk_guid, err
                );
                let _ = self.o_q.send(dl_result(job, false, None, None));
                return;
            }
        };

        let size = data.len() as i64;
        let seg_offset = job.shm.offset;
        let seg_size = job.shm.size();
        if size > seg_size {
            // Python logs a fatal error and then fails on the slice
            // assignment; the failure result is the observable behavior.
            error!("Downloaded chunk is longer than SharedMemorySegment!");
            let _ = self.o_q.send(dl_result(job, false, None, None));
            return;
        }

        let copied = with_shm_lock(&self.shm, |buf| {
            let start = seg_offset as usize;
            let end = start + data.len();
            if end > buf.len() {
                warn!("Shared memory segment out of bounds for chunk {}", job.chunk_guid);
                false
            } else {
                buf[start..end].copy_from_slice(&data);
                true
            }
        });

        if copied {
            let _ = self.o_q.send(dl_result(job, true, Some(compressed), Some(size)));
        } else {
            let _ = self.o_q.send(dl_result(job, false, None, None));
        }
    }
}
/// Create a file symlink (file target) cross-platform.
#[cfg(unix)]
fn make_symlink(target: &str, link: &Path) -> io::Result<()> {
    std::os::unix::fs::symlink(target, link)
}

/// Create a file symlink (file target) cross-platform.
#[cfg(windows)]
fn make_symlink(target: &str, link: &Path) -> io::Result<()> {
    std::os::windows::fs::symlink_file(target, link)
}

#[cfg(not(any(unix, windows)))]
fn make_symlink(_target: &str, _link: &Path) -> io::Result<()> {
    Err(io::Error::new(io::ErrorKind::Unsupported, "symlinks are not supported on this platform"))
}

/// Set the executable bits (0o111) on a file, mirroring the Python chmod.
/// A no-op on Windows, where the executable bit has no meaning.
#[cfg(unix)]
fn make_executable(path: &Path, silent: bool) {
    use std::os::unix::fs::PermissionsExt;
    match fs::metadata(path) {
        Ok(meta) => {
            let mut perms = meta.permissions();
            perms.set_mode(meta.permissions().mode() | 0o111);
            if let Err(err) = fs::set_permissions(path, perms) {
                if !silent {
                    error!("chmod file failed: {:?}", err);
                }
            }
        }
        Err(err) => {
            if !silent {
                error!("chmod file failed: {:?}", err);
            }
        }
    }
}

#[cfg(not(unix))]
fn make_executable(_path: &Path, _silent: bool) {
    debug!("MAKE_EXECUTABLE is a no-op on this platform");
}

/// Build a FileWorkerOutput result from a task plus outcome fields.
fn writer_result(j: &WriterTask, success: bool, size: i64) -> FileQueueOutput {
    FileQueueOutput::Result(WriterTaskResult {
        filename: j.filename.clone(),
        flags: j.flags,
        chunk_offset: j.chunk_offset,
        chunk_size: j.chunk_size,
        chunk_guid: j.chunk_guid,
        shared_memory: j.shared_memory.clone(),
        old_file: j.old_file.clone(),
        cache_file: j.cache_file.clone(),
        success,
        size,
    })
}

/// Read up to size bytes from src_path (seeking to offset first when
/// nonzero) and append them to dst. Mirrors the Python cache/old-file copy.
fn copy_chunk<W: Write>(dst: &mut W, src_path: &Path, offset: i64, size: i64) -> io::Result<()> {
    let mut src = File::open(src_path)?;
    if offset != 0 {
        src.seek(SeekFrom::Start(offset as u64))?;
    }
    let mut data = Vec::new();
    src.by_ref().take(size as u64).read_to_end(&mut data)?;
    dst.write_all(&data)?;
    Ok(())
}

/// File worker: applies filesystem operations (create, open, close, rename,
/// symlink, delete, chmod) and copies downloaded chunk data from shared
/// memory or cache files into game files. Port of the Python FileWorker.
pub struct FileWorker {
    q: Receiver<FileQueueItem>,
    o_q: Sender<FileQueueOutput>,
    base_path: PathBuf,
    cache_path: PathBuf,
    shm: ShmBuffer,
    case_insensitive: bool,
}

impl FileWorker {
    /// Mirrors the Python constructor. cache_path defaults to
    /// base_path/.cache when None; Python defaults case_insensitive to true.
    pub fn new(
        queue: Receiver<FileQueueItem>,
        out_queue: Sender<FileQueueOutput>,
        base_path: impl Into<PathBuf>,
        shm: ShmBuffer,
        cache_path: Option<impl Into<PathBuf>>,
        case_insensitive: bool,
    ) -> Self {
        let base_path = base_path.into();
        let cache_path = cache_path
            .map(Into::into)
            .unwrap_or_else(|| base_path.join(".cache"));
        Self {
            q: queue,
            o_q: out_queue,
            base_path,
            cache_path,
            shm,
            case_insensitive,
        }
    }

    /// Worker loop: consumes writer tasks until a TerminateWorkerTask
    /// arrives (forwarded to the result queue) or the queue disconnects.
    pub fn run(&self) {
        debug!("File worker reporting for duty!");
        let mut current_file: Option<File> = None;
        let mut last_filename = String::new();

        loop {
            let j = match self.q.recv_timeout(Duration::from_secs(10)) {
                Ok(FileQueueItem::Task(task)) => task,
                Ok(FileQueueItem::Terminate(_)) => {
                    current_file = None;
                    debug!("Worker received termination signal, shutting down...");
                    let _ = self.o_q.send(FileQueueOutput::Terminate(TerminateWorkerTask));
                    break;
                }
                Err(RecvTimeoutError::Timeout) => {
                    warn!("Writer queue empty!");
                    continue;
                }
                Err(RecvTimeoutError::Disconnected) => break,
            };

            // Resolve the target directory: os.path.split plus a base_path
            // join, then the optional case-insensitive directory search.
            let path = Path::new(&j.filename);
            let dir_part = path.parent().unwrap_or_else(|| Path::new(""));
            let file_name = path.file_name().unwrap_or_else(|| path.as_os_str());
            let mut file_dir = self.base_path.join(dir_part);
            if self.case_insensitive {
                let dir_str = file_dir.to_string_lossy().into_owned();
                file_dir = PathBuf::from(case_insensitive_file_search(&dir_str));
            }
            if let Err(err) = fs::create_dir_all(&file_dir) {
                error!("Creating directory for {} failed: {:?}", j.filename, err);
                let _ = self.o_q.send(writer_result(&j, false, 0));
                current_file = None;
                continue;
            }
            let full_path = file_dir.join(file_name);

            if j.flags.contains(TaskFlags::CREATE_EMPTY_FILE) {
                match OpenOptions::new().append(true).create(true).open(&full_path) {
                    Ok(_file) => {
                        let _ = self.o_q.send(writer_result(&j, true, 0));
                    }
                    Err(err) => {
                        error!("Creating empty file {} failed: {:?}", j.filename, err);
                        let _ = self.o_q.send(writer_result(&j, false, 0));
                        current_file = None;
                    }
                }
                continue;
            }

            if j.flags.contains(TaskFlags::CREATE_SYMLINK) {
                if current_file.is_some() {
                    warn!("Trying to create symlink without closing first!");
                    current_file = None;
                }
                let old_target = match &j.old_file {
                    Some(old) => old.clone(),
                    None => {
                        warn!("Symlink task without old_file: {}", j.filename);
                        let _ = self.o_q.send(writer_result(&j, false, 0));
                        continue;
                    }
                };
                let link_res = match make_symlink(&old_target, &full_path) {
                    Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                        fs::remove_file(&full_path)
                            .and_then(|_| make_symlink(&old_target, &full_path))
                    }
                    other => other,
                };
                if let Err(err) = link_res {
                    error!("Creating symlink failed: {:?}", err);
                    let _ = self.o_q.send(writer_result(&j, false, 0));
                    continue;
                }
                let _ = self.o_q.send(writer_result(&j, true, 0));
                continue;
            }

            if j.flags.contains(TaskFlags::OPEN_FILE) {
                if current_file.is_some() {
                    warn!(
                        "Opening new file {} without closing previous! {}",
                        j.filename, last_filename
                    );
                }
                match OpenOptions::new().write(true).create(true).truncate(true).open(&full_path) {
                    Ok(file) => {
                        current_file = Some(file);
                        last_filename = j.filename.clone();
                        let _ = self.o_q.send(writer_result(&j, true, 0));
                    }
                    Err(err) => {
                        error!("Opening file {} failed: {:?}", j.filename, err);
                        let _ = self.o_q.send(writer_result(&j, false, 0));
                        current_file = None;
                    }
                }
                continue;
            }

            if j.flags.contains(TaskFlags::CLOSE_FILE) {
                if current_file.take().is_none() {
                    warn!("Asking to close file that is not open: {}", j.filename);
                }
                let _ = self.o_q.send(writer_result(&j, true, 0));
                continue;
            }

            if j.flags.contains(TaskFlags::RENAME_FILE) {
                if current_file.is_some() {
                    warn!("Trying to rename file without closing first!");
                    current_file = None;
                }
                if j.flags.contains(TaskFlags::DELETE_FILE) {
                    if let Err(err) = fs::remove_file(&full_path) {
                        error!("Removing file failed: {:?}", err);
                        let _ = self.o_q.send(writer_result(&j, false, 0));
                        continue;
                    }
                }
                let old_rel = match &j.old_file {
                    Some(old) => old,
                    None => {
                        warn!("Rename task without old_file: {}", j.filename);
                        let _ = self.o_q.send(writer_result(&j, false, 0));
                        continue;
                    }
                };
                // Python applies the case-insensitive search here
                // unconditionally, regardless of self.case_insensitive.
                let old_path =
                    case_insensitive_file_search(&self.base_path.join(old_rel).to_string_lossy());
                if let Err(err) = fs::rename(&old_path, &full_path) {
                    error!("Renaming file failed: {:?}", err);
                    let _ = self.o_q.send(writer_result(&j, false, 0));
                    continue;
                }
                let _ = self.o_q.send(writer_result(&j, true, 0));
                continue;
            }

            if j.flags.contains(TaskFlags::DELETE_FILE) {
                if current_file.is_some() {
                    warn!("Trying to delete file without closing first!");
                    current_file = None;
                }
                if let Err(err) = fs::remove_file(&full_path) {
                    if !j.flags.contains(TaskFlags::SILENT) {
                        error!("Removing file failed: {:?}", err);
                    }
                }
                // Python always reports success in this branch.
                let _ = self.o_q.send(writer_result(&j, true, 0));
                continue;
            }

            if j.flags.contains(TaskFlags::MAKE_EXECUTABLE) {
                if current_file.is_some() {
                    warn!("Trying to chmod file without closing first!");
                    current_file = None;
                }
                make_executable(&full_path, j.flags.contains(TaskFlags::SILENT));
                // Python always reports success in this branch.
                let _ = self.o_q.send(writer_result(&j, true, 0));
                continue;
            }

            // No flag branch matched: this is a data-write task. Python
            // sources the bytes from shared memory, a cache file, or an
            // existing file, in that order, and always reports
            // size = chunk_size.
            let mut write_err: Option<io::Error> = None;
            match current_file.as_mut() {
                None => {
                    warn!("Write task without an open file: {}", j.filename);
                    write_err = Some(io::Error::new(io::ErrorKind::Other, "no open file"));
                }
                Some(file) => {
                    if let Some(seg) = &j.shared_memory {
                        let start = seg.offset + j.chunk_offset;
                        let end = start + j.chunk_size;
                        if start < 0 || j.chunk_size < 0 || end < start {
                            warn!("Invalid shared memory range for {}", j.filename);
                            write_err = Some(io::Error::new(
                                io::ErrorKind::InvalidInput,
                                "invalid shm range",
                            ));
                        } else {
                            let s = start as usize;
                            let e = end as usize;
                            write_err = with_shm_lock(&self.shm, |buf| {
                                if e > buf.len() {
                                    warn!("Shared memory range out of bounds for {}", j.filename);
                                    Some(io::Error::new(
                                        io::ErrorKind::InvalidInput,
                                        "shm range out of bounds",
                                    ))
                                } else {
                                    file.write_all(&buf[s..e]).err()
                                }
                            });
                        }
                    } else if let Some(cache) = &j.cache_file {
                        if let Err(err) = copy_chunk(file, &self.cache_path.join(cache), j.chunk_offset, j.chunk_size) {
                            write_err = Some(err);
                        }
                    } else if let Some(old) = &j.old_file {
                        if let Err(err) = copy_chunk(file, &self.base_path.join(old), j.chunk_offset, j.chunk_size) {
                            write_err = Some(err);
                        }
                    }
                    // None of the sources set: Python writes nothing and
                    // still reports success.
                }
            }
            match write_err {
                None => {
                    let _ = self.o_q.send(writer_result(&j, true, j.chunk_size));
                }
                Some(err) => {
                    warn!("Something in writing a file failed: {:?}", err);
                    let _ = self.o_q.send(writer_result(&j, false, j.chunk_size));
                }
            }
        }
    }
}
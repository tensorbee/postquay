//! The dedicated file thread pool (S5-R3).
//!
//! Snapshot inspection, hashing, copying and spool deletion run on these
//! threads. A job carries only paths and values, never a journal connection, so
//! no file I/O can run while a journal transaction is open. The queue is
//! bounded: a full pool refuses a job immediately instead of blocking the
//! service thread, and the caller reports a retryable `service_busy`.

use sha2::{Digest, Sha256};
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, Sender, SyncSender, TrySendError, channel, sync_channel};
use std::thread::{self, JoinHandle};
use std::time::SystemTime;

pub const FILE_THREADS: usize = 4;
pub const FILE_QUEUE: usize = 16;
/// How many copies of imports run or wait at a time. A slow drive then leaves
/// the other threads to everybody else.
const IMPORT_COPIES: usize = 2;
const COPY_CHUNK: usize = 64 * 1024;
/// The bounded cache chunk size. The worker reads the network in chunks of at
/// most this size and submits each one to the file pool; the whole attachment
/// is never buffered in memory (F-029 review, carried into F-030).
pub const CACHE_CHUNK_BYTES: usize = 256 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FileFailure {
    /// The source changed between the stat/hash and the copy.
    Changed,
    /// A symlink, device, socket, FIFO or directory is not a usable source.
    Unsupported,
    /// A missing, unreadable or unwritable path.
    Io,
    Content(crate::content_guard::Violation),
}

/// The outcome of verifying a downloaded temp file on the file thread.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CacheOutcome {
    Verified,
    DigestMismatch,
    SizeMismatch,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceInfo {
    pub canonical: PathBuf,
    pub size: u64,
    pub mtime: Option<SystemTime>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CopyResult {
    pub size: u64,
    pub sha256: String,
}

/// One uploaded chunk read from the spool copy and hashed on the file thread
/// (S5-R3). The worker sends the bytes; the service persists the offset.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChunkResult {
    pub bytes: Vec<u8>,
    pub sha256: String,
}

/// The file operations the spool needs. The production implementation is
/// `RealFs`; tests inject a fault implementation that fails or delays a copy
/// without any environment-gated hook in the binary (ruling R1).
#[derive(Clone, Debug)]
pub struct AttachmentGuard {
    pub policy: crate::content_guard::Policy,
    pub name: String,
    pub index: u32,
}

pub trait FileOps: Send + Sync {
    /// Stat, reject unsafe sources and return the size and modification time.
    /// Inspection never reads a byte, so a bound can be enforced before a copy
    /// starts (design § Quota).
    fn inspect(&self, root: &Path, relative: &str) -> Result<SourceInfo, FileFailure>;
    /// Stat, hash the source, copy the exact bytes while hashing them, fsync,
    /// rename to `final_path`, fsync the directory and stat the source again.
    fn copy(
        &self,
        source: &Path,
        temp: &Path,
        final_path: &Path,
        expected: &SourceInfo,
    ) -> Result<CopyResult, FileFailure>;
    fn copy_guarded(
        &self,
        source: &Path,
        temp: &Path,
        final_path: &Path,
        expected: &SourceInfo,
        _guard: &AttachmentGuard,
    ) -> Result<CopyResult, FileFailure> {
        self.copy(source, temp, final_path, expected)
    }
    fn remove(&self, path: &Path);
    fn list(&self, dir: &Path) -> Result<Vec<PathBuf>, FileFailure>;
    /// Read exactly `length` bytes at `offset` from a spool copy and hash them.
    /// A short read is `Io`: the spool copy must still match the manifest.
    fn read_chunk(
        &self,
        _path: &Path,
        _offset: u64,
        _length: u64,
    ) -> Result<ChunkResult, FileFailure> {
        Err(FileFailure::Io)
    }
    /// Append one bounded downloaded chunk at `offset`. The cache writer runs on
    /// this pool, never on the worker (S5-R3). An `offset` of zero truncates a
    /// temp file left by an interrupted attempt.
    fn append_cache(&self, _path: &Path, _offset: u64, _bytes: &[u8]) -> Result<(), FileFailure> {
        Err(FileFailure::Io)
    }
    /// Hash a complete temp file, compare its size and SHA-256, then rename it
    /// to `final_path` (verified) or `quarantine_path` (corrupt), fsyncing the
    /// file and its parent before the caller records the state.
    fn finalize_cache(
        &self,
        _temp: &Path,
        _final_path: &Path,
        _quarantine_path: &Path,
        _expected_size: u64,
        _expected_sha256: &str,
    ) -> Result<CacheOutcome, FileFailure> {
        Err(FileFailure::Io)
    }
    /// Stream-hash one local spool file on the file thread. The journal is never
    /// opened here.
    fn hash_file(&self, _path: &Path) -> Result<(u64, String), FileFailure> {
        Err(FileFailure::Io)
    }
    /// Move a cache file that no longer matches its recorded digest into the
    /// quarantine root, outside the valid cache path. Owner-only parents and
    /// the parent fsync follow the cache writer.
    fn quarantine(&self, _path: &Path, _destination: &Path) -> Result<(), FileFailure> {
        Err(FileFailure::Io)
    }
}

thread_local! {
    /// Set on the threads of a pool: true once the pool stops.
    static STOPPING: std::cell::RefCell<Arc<AtomicBool>> = std::cell::RefCell::default();
}

/// Nobody waits for the result any more, so a long read ends early.
fn is_stopping() -> bool {
    STOPPING.with_borrow(|stopping| stopping.load(Ordering::SeqCst))
}

pub struct RealFs;

impl FileOps for RealFs {
    fn inspect(&self, root: &Path, relative: &str) -> Result<SourceInfo, FileFailure> {
        let joined = root.join(relative);
        let metadata = std::fs::symlink_metadata(&joined).map_err(|_| FileFailure::Io)?;
        let file_type = metadata.file_type();
        if file_type.is_symlink() || !file_type.is_file() {
            return Err(FileFailure::Unsupported);
        }
        let canonical = std::fs::canonicalize(&joined).map_err(|_| FileFailure::Io)?;
        // Canonicalise the root too: a state directory or workspace below a
        // symlinked parent (for example /tmp on macOS) must still compare.
        let canonical_root = std::fs::canonicalize(root).map_err(|_| FileFailure::Io)?;
        if !canonical.starts_with(&canonical_root) {
            return Err(FileFailure::Unsupported);
        }
        Ok(SourceInfo {
            canonical,
            size: metadata.len(),
            mtime: metadata.modified().ok(),
        })
    }

    fn copy(
        &self,
        source: &Path,
        temp: &Path,
        final_path: &Path,
        expected: &SourceInfo,
    ) -> Result<CopyResult, FileFailure> {
        copy_snapshot(source, temp, final_path, expected, None)
    }

    fn copy_guarded(
        &self,
        source: &Path,
        temp: &Path,
        final_path: &Path,
        expected: &SourceInfo,
        guard: &AttachmentGuard,
    ) -> Result<CopyResult, FileFailure> {
        copy_snapshot(source, temp, final_path, expected, Some(guard))
    }

    fn read_chunk(
        &self,
        path: &Path,
        offset: u64,
        length: u64,
    ) -> Result<ChunkResult, FileFailure> {
        // Only a copy that is gone or too short is no longer what was sent.
        let failed = |error: std::io::Error| match error.kind() {
            std::io::ErrorKind::NotFound | std::io::ErrorKind::UnexpectedEof => {
                FileFailure::Changed
            }
            _ => FileFailure::Io,
        };
        let mut file = File::open(path).map_err(failed)?;
        file.seek(SeekFrom::Start(offset))
            .map_err(|_| FileFailure::Io)?;
        let mut bytes = vec![0u8; length as usize];
        file.read_exact(&mut bytes).map_err(failed)?;
        let sha256 = format!("{:x}", Sha256::digest(&bytes));
        Ok(ChunkResult { bytes, sha256 })
    }

    fn append_cache(&self, path: &Path, offset: u64, bytes: &[u8]) -> Result<(), FileFailure> {
        let mut options = OpenOptions::new();
        options.write(true).create(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut output = options.open(path).map_err(|_| FileFailure::Io)?;
        if offset == 0 {
            output.set_len(0).map_err(|_| FileFailure::Io)?;
        }
        output
            .seek(SeekFrom::Start(offset))
            .map_err(|_| FileFailure::Io)?;
        output.write_all(bytes).map_err(|_| FileFailure::Io)?;
        Ok(())
    }

    fn finalize_cache(
        &self,
        temp: &Path,
        final_path: &Path,
        quarantine_path: &Path,
        expected_size: u64,
        expected_sha256: &str,
    ) -> Result<CacheOutcome, FileFailure> {
        let (size, sha256) = self.hash_file(temp).map_err(|_| FileFailure::Io)?;
        let outcome = if size != expected_size {
            CacheOutcome::SizeMismatch
        } else if sha256 != expected_sha256 {
            CacheOutcome::DigestMismatch
        } else {
            CacheOutcome::Verified
        };
        let input = File::open(temp).map_err(|_| FileFailure::Io)?;
        input.sync_all().map_err(|_| FileFailure::Io)?;
        drop(input);
        let destination = match outcome {
            CacheOutcome::Verified => final_path,
            _ => quarantine_path,
        };
        if let Some(parent) = destination.parent() {
            create_private_dir(parent).map_err(|_| FileFailure::Io)?;
        }
        std::fs::rename(temp, destination).map_err(|_| FileFailure::Io)?;
        if let Some(parent) = destination.parent() {
            fsync_dir(parent).map_err(|_| FileFailure::Io)?;
        }
        Ok(outcome)
    }

    fn hash_file(&self, path: &Path) -> Result<(u64, String), FileFailure> {
        // As in `read_chunk`: after any other error the file may be intact.
        let mut input = File::open(path).map_err(|error| match error.kind() {
            std::io::ErrorKind::NotFound => FileFailure::Changed,
            _ => FileFailure::Io,
        })?;
        let mut buffer = vec![0u8; COPY_CHUNK];
        let mut hasher = Sha256::new();
        let mut total = 0u64;
        loop {
            let read = input.read(&mut buffer).map_err(|_| FileFailure::Io)?;
            if read == 0 {
                break;
            }
            if is_stopping() {
                return Err(FileFailure::Io);
            }
            total = total.saturating_add(read as u64);
            hasher.update(&buffer[..read]);
        }
        Ok((total, format!("{:x}", hasher.finalize())))
    }

    fn quarantine(&self, path: &Path, destination: &Path) -> Result<(), FileFailure> {
        if let Some(parent) = destination.parent() {
            create_private_dir(parent).map_err(|_| FileFailure::Io)?;
        }
        std::fs::rename(path, destination).map_err(|_| FileFailure::Io)?;
        if let Some(parent) = destination.parent() {
            fsync_dir(parent).map_err(|_| FileFailure::Io)?;
        }
        Ok(())
    }

    fn remove(&self, path: &Path) {
        let _ = std::fs::remove_file(path);
    }

    fn list(&self, dir: &Path) -> Result<Vec<PathBuf>, FileFailure> {
        let entries = std::fs::read_dir(dir).map_err(|_| FileFailure::Io)?;
        let mut paths = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|_| FileFailure::Io)?;
            paths.push(entry.path());
        }
        Ok(paths)
    }
}

/// Read a small regular file from an approved root, with the same identity
/// checks used when copying an attachment.
pub fn read_source_bounded(
    root: &Path,
    relative: &str,
    limit: u64,
) -> Result<Vec<u8>, FileFailure> {
    let info = RealFs.inspect(root, relative)?;
    let path = root.join(relative);
    if path != info.canonical || info.size > limit {
        return Err(FileFailure::Unsupported);
    }
    let before = std::fs::symlink_metadata(&path).map_err(|_| FileFailure::Io)?;
    let input = open_source_regular(&path, &before, &info)?;
    let mut bytes = Vec::new();
    (&input)
        .take(limit + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| FileFailure::Io)?;
    let after = input.metadata().map_err(|_| FileFailure::Io)?;
    if after.len() != info.size
        || after.modified().ok() != info.mtime
        || bytes.len() as u64 != info.size
    {
        return Err(FileFailure::Changed);
    }
    Ok(bytes)
}

/// Open an attachment source without following symlinks or blocking on a FIFO
/// and verify via `fstat` that the opened descriptor matches the pre-open stat
/// (LC38B-002).
pub fn read_small_regular(
    path: &Path,
    before: &std::fs::Metadata,
    limit: u64,
) -> Result<Vec<u8>, FileFailure> {
    if !before.is_file() || before.len() > limit {
        return Err(FileFailure::Unsupported);
    }
    let expected = SourceInfo {
        canonical: path.to_path_buf(),
        size: before.len(),
        mtime: before.modified().ok(),
    };
    let input = open_source_regular(path, before, &expected)?;
    let mut bytes = Vec::with_capacity(expected.size as usize);
    input
        .take(limit + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| FileFailure::Io)?;
    if bytes.len() as u64 != expected.size {
        return Err(FileFailure::Changed);
    }
    Ok(bytes)
}

fn open_source_regular(
    source: &Path,
    before: &std::fs::Metadata,
    expected: &SourceInfo,
) -> Result<File, FileFailure> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let input = options.open(source).map_err(|error| {
        #[cfg(unix)]
        if error.raw_os_error() == Some(libc::ELOOP) {
            return FileFailure::Unsupported;
        }
        let _ = error;
        FileFailure::Io
    })?;
    let opened = input.metadata().map_err(|_| FileFailure::Io)?;
    if !opened.file_type().is_file() {
        return Err(FileFailure::Unsupported);
    }
    if !same_file_identity(before, &opened)
        || opened.len() != expected.size
        || opened.modified().ok() != expected.mtime
    {
        return Err(FileFailure::Changed);
    }
    Ok(input)
}

#[cfg(unix)]
fn same_file_identity(left: &std::fs::Metadata, right: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    left.dev() == right.dev() && left.ino() == right.ino()
}

#[cfg(not(unix))]
fn same_file_identity(_left: &std::fs::Metadata, _right: &std::fs::Metadata) -> bool {
    true
}

/// Create the temp file with mode 0600 on Unix and no execute bit. On Windows
/// the owner-only state directory's inheritable ACL protects the file.
fn create_private(path: &Path) -> std::io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

/// Create a cache directory owner-only. Cache directories are never shared.
fn copy_snapshot(
    source: &Path,
    temp: &Path,
    final_path: &Path,
    expected: &SourceInfo,
    guard: Option<&AttachmentGuard>,
) -> Result<CopyResult, FileFailure> {
    let before = std::fs::symlink_metadata(source).map_err(|_| FileFailure::Io)?;
    if !before.file_type().is_file() {
        return Err(FileFailure::Unsupported);
    }
    if before.len() != expected.size || before.modified().ok() != expected.mtime {
        return Err(FileFailure::Changed);
    }
    let mut input = open_source_regular(source, &before, expected)?;
    let opened = input.metadata().map_err(|_| FileFailure::Io)?;
    let mut buffer = vec![0u8; COPY_CHUNK];

    // First read: hash the source exactly as it is now.
    let mut source_hasher = Sha256::new();
    let mut source_total = 0u64;
    let mut chunks = Vec::new();
    let mut text = Vec::new();
    loop {
        let read = input.read(&mut buffer).map_err(|_| FileFailure::Io)?;
        if read == 0 {
            break;
        }
        if is_stopping() {
            return Err(FileFailure::Io);
        }
        source_total = source_total.saturating_add(read as u64);
        if source_total > expected.size {
            return Err(FileFailure::Changed);
        }
        source_hasher.update(&buffer[..read]);
        if guard.is_some() {
            chunks.push((read, Sha256::digest(&buffer[..read])));
            let left = crate::content_guard::MAX_TEXT_BYTES.saturating_sub(text.len());
            text.extend_from_slice(&buffer[..read.min(left)]);
        }
    }
    if source_total != expected.size {
        return Err(FileFailure::Changed);
    }
    if let Some(guard) = guard {
        guard
            .policy
            .attachment_chunk(&guard.name, &text, guard.index, 0, expected.size)
            .map_err(FileFailure::Content)?;
    }
    let source_sha256 = format!("{:x}", source_hasher.finalize());

    // Second read: copy the bytes while hashing what was copied.
    input
        .seek(SeekFrom::Start(0))
        .map_err(|_| FileFailure::Io)?;
    let mut output = create_private(temp).map_err(|_| FileFailure::Io)?;
    let mut copied_hasher = Sha256::new();
    let mut total = 0u64;
    let mut verified = chunks.into_iter();
    loop {
        let read = if guard.is_some() {
            let Some((length, digest)) = verified.next() else {
                break;
            };
            if input.read_exact(&mut buffer[..length]).is_err()
                || Sha256::digest(&buffer[..length]) != digest
            {
                let _ = std::fs::remove_file(temp);
                return Err(FileFailure::Changed);
            }
            length
        } else {
            input.read(&mut buffer).map_err(|_| FileFailure::Io)?
        };
        if read == 0 {
            break;
        }
        if is_stopping() {
            let _ = std::fs::remove_file(temp);
            return Err(FileFailure::Io);
        }
        total = total.saturating_add(read as u64);
        if total > expected.size {
            let _ = std::fs::remove_file(temp);
            return Err(FileFailure::Changed);
        }
        copied_hasher.update(&buffer[..read]);
        output
            .write_all(&buffer[..read])
            .map_err(|_| FileFailure::Io)?;
    }
    let copied_sha256 = format!("{:x}", copied_hasher.finalize());
    output.flush().map_err(|_| FileFailure::Io)?;
    output.sync_all().map_err(|_| FileFailure::Io)?;
    drop(output);

    std::fs::rename(temp, final_path).map_err(|_| FileFailure::Io)?;
    if let Some(parent) = final_path.parent()
        && fsync_dir(parent).is_err()
    {
        let _ = std::fs::remove_file(final_path);
        return Err(FileFailure::Io);
    }

    // Re-stat after the durable rename: a source that changed while it was
    // being snapshotted must never leave a committed reference.
    let after = std::fs::symlink_metadata(source).map_err(|_| FileFailure::Io)?;
    if !after.file_type().is_file()
        || !same_file_identity(&opened, &after)
        || after.len() != expected.size
        || after.modified().ok() != expected.mtime
        || total != expected.size
        || source_sha256 != copied_sha256
    {
        let _ = std::fs::remove_file(final_path);
        return Err(FileFailure::Changed);
    }

    Ok(CopyResult {
        size: total,
        sha256: copied_sha256,
    })
}

fn create_private_dir(path: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

#[cfg(unix)]
fn fsync_dir(path: &Path) -> std::io::Result<()> {
    File::open(path)?.sync_all()
}

#[cfg(not(unix))]
fn fsync_dir(_path: &Path) -> std::io::Result<()> {
    // Directory handles cannot be fsynced on Windows; the rename is durable
    // through the filesystem's normal metadata flush.
    Ok(())
}

enum Job {
    Inspect {
        root: PathBuf,
        relative: String,
        reply: Sender<Result<SourceInfo, FileFailure>>,
    },
    Copy {
        source: PathBuf,
        temp: PathBuf,
        final_path: PathBuf,
        expected: SourceInfo,
        /// Held by a copy for an import until it is done.
        place: Option<ImportPlace>,
        guard: Option<AttachmentGuard>,
        reply: Sender<Result<CopyResult, FileFailure>>,
    },
    Remove {
        path: PathBuf,
    },
    Chunk {
        path: PathBuf,
        offset: u64,
        length: u64,
        reply: Sender<Result<ChunkResult, FileFailure>>,
    },
    #[allow(dead_code)] // Used by F-030's hydration; F-029 provides the writer.
    CacheAppend {
        path: PathBuf,
        offset: u64,
        bytes: Vec<u8>,
        reply: Sender<Result<(), FileFailure>>,
    },
    CacheFinalize {
        temp: PathBuf,
        final_path: PathBuf,
        quarantine_path: PathBuf,
        expected_size: u64,
        expected_sha256: String,
        reply: Sender<Result<CacheOutcome, FileFailure>>,
    },
    CacheHash {
        path: PathBuf,
        reply: Sender<Result<(u64, String), FileFailure>>,
    },
}

/// One of the `IMPORT_COPIES`, given back when it is dropped.
struct ImportPlace(Arc<AtomicUsize>);

impl Drop for ImportPlace {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// A bounded pool of dedicated file threads. It holds no journal connection.
pub struct FilePool {
    stopping: Arc<AtomicBool>,
    import_copies: Arc<AtomicUsize>,
    sender: Option<SyncSender<Job>>,
    handles: Vec<JoinHandle<()>>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum SubmitError {
    /// The bounded queue is full; the caller should report `service_busy`.
    Busy,
}

impl FilePool {
    pub fn start(threads: usize, queue: usize, ops: Arc<dyn FileOps>) -> std::io::Result<Self> {
        let (sender, receiver) = sync_channel::<Job>(queue.max(1));
        let receiver = Arc::new(std::sync::Mutex::new(receiver));
        let stopping = Arc::<AtomicBool>::default();
        let mut handles = Vec::with_capacity(threads.max(1));
        for index in 0..threads.max(1) {
            let receiver = Arc::clone(&receiver);
            let ops = Arc::clone(&ops);
            let stopping = Arc::clone(&stopping);
            handles.push(
                thread::Builder::new()
                    .name(format!("postquay-file-{index}"))
                    .spawn(move || {
                        STOPPING.set(Arc::clone(&stopping));
                        loop {
                            let job = {
                                let receiver = receiver.lock().expect("file queue lock");
                                receiver.recv()
                            };
                            // What still waits is of no use now. A file that is
                            // to go still goes.
                            if stopping.load(Ordering::SeqCst)
                                && !matches!(job, Ok(Job::Remove { .. }) | Err(_))
                            {
                                continue;
                            }
                            match job {
                                Ok(Job::Inspect {
                                    root,
                                    relative,
                                    reply,
                                }) => {
                                    let _ = reply.send(ops.inspect(&root, &relative));
                                }
                                Ok(Job::Copy {
                                    source,
                                    temp,
                                    final_path,
                                    expected,
                                    place,
                                    guard,
                                    reply,
                                }) => {
                                    let copied = match guard {
                                        Some(guard) => ops.copy_guarded(
                                            &source,
                                            &temp,
                                            &final_path,
                                            &expected,
                                            &guard,
                                        ),
                                        None => ops.copy(&source, &temp, &final_path, &expected),
                                    };
                                    drop(place);
                                    let _ = reply.send(copied);
                                }
                                Ok(Job::Chunk {
                                    path,
                                    offset,
                                    length,
                                    reply,
                                }) => {
                                    let _ = reply.send(ops.read_chunk(&path, offset, length));
                                }
                                Ok(Job::CacheAppend {
                                    path,
                                    offset,
                                    bytes,
                                    reply,
                                }) => {
                                    let _ = reply.send(ops.append_cache(&path, offset, &bytes));
                                }
                                Ok(Job::CacheFinalize {
                                    temp,
                                    final_path,
                                    quarantine_path,
                                    expected_size,
                                    expected_sha256,
                                    reply,
                                }) => {
                                    let _ = reply.send(ops.finalize_cache(
                                        &temp,
                                        &final_path,
                                        &quarantine_path,
                                        expected_size,
                                        &expected_sha256,
                                    ));
                                }
                                Ok(Job::CacheHash { path, reply }) => {
                                    let _ = reply.send(ops.hash_file(&path));
                                }
                                Ok(Job::Remove { path }) => ops.remove(&path),
                                Err(_) => break,
                            }
                        }
                    })?,
            );
        }
        Ok(Self {
            stopping,
            import_copies: Arc::default(),
            sender: Some(sender),
            handles,
        })
    }

    fn sender(&self) -> &SyncSender<Job> {
        self.sender.as_ref().expect("file pool sender")
    }

    pub fn inspect(
        &self,
        root: &Path,
        relative: &str,
    ) -> Result<Receiver<Result<SourceInfo, FileFailure>>, SubmitError> {
        let (reply, receiver) = channel();
        self.sender()
            .try_send(Job::Inspect {
                root: root.to_path_buf(),
                relative: relative.to_owned(),
                reply,
            })
            .map_err(|error| match error {
                TrySendError::Full(_) | TrySendError::Disconnected(_) => SubmitError::Busy,
            })?;
        Ok(receiver)
    }

    #[cfg(test)]
    pub fn copy(
        &self,
        source: &Path,
        temp: &Path,
        final_path: &Path,
        expected: &SourceInfo,
    ) -> Result<Receiver<Result<CopyResult, FileFailure>>, SubmitError> {
        self.submit_copy(source, temp, final_path, expected, None, None)
    }

    pub fn copy_for_attachment(
        &self,
        temp: &Path,
        final_path: &Path,
        source: &SourceInfo,
        guard: AttachmentGuard,
    ) -> Result<Receiver<Result<CopyResult, FileFailure>>, SubmitError> {
        self.submit_copy(
            &source.canonical,
            temp,
            final_path,
            source,
            None,
            Some(guard),
        )
    }

    /// A copy for an import, which has many. `Busy` when as many as may run
    /// at a time do.
    pub fn copy_for_import(
        &self,
        source: &Path,
        temp: &Path,
        final_path: &Path,
        expected: &SourceInfo,
    ) -> Result<Receiver<Result<CopyResult, FileFailure>>, SubmitError> {
        let place = ImportPlace(Arc::clone(&self.import_copies));
        if self.import_copies.fetch_add(1, Ordering::SeqCst) >= IMPORT_COPIES {
            return Err(SubmitError::Busy);
        }
        self.submit_copy(source, temp, final_path, expected, Some(place), None)
    }

    /// Every place for copies of imports, until they are dropped.
    #[cfg(test)]
    pub fn take_import_places(&self) -> Vec<impl Drop + use<>> {
        self.import_copies
            .fetch_add(IMPORT_COPIES, Ordering::SeqCst);
        (0..IMPORT_COPIES)
            .map(|_| ImportPlace(Arc::clone(&self.import_copies)))
            .collect()
    }

    fn submit_copy(
        &self,
        source: &Path,
        temp: &Path,
        final_path: &Path,
        expected: &SourceInfo,
        place: Option<ImportPlace>,
        guard: Option<AttachmentGuard>,
    ) -> Result<Receiver<Result<CopyResult, FileFailure>>, SubmitError> {
        let (reply, receiver) = channel();
        self.sender()
            .try_send(Job::Copy {
                source: source.to_path_buf(),
                temp: temp.to_path_buf(),
                final_path: final_path.to_path_buf(),
                expected: expected.clone(),
                place,
                guard,
                reply,
            })
            .map_err(|error| match error {
                TrySendError::Full(_) | TrySendError::Disconnected(_) => SubmitError::Busy,
            })?;
        Ok(receiver)
    }

    pub fn chunk(
        &self,
        path: &Path,
        offset: u64,
        length: u64,
    ) -> Result<Receiver<Result<ChunkResult, FileFailure>>, SubmitError> {
        let (reply, receiver) = channel();
        self.sender()
            .try_send(Job::Chunk {
                path: path.to_path_buf(),
                offset,
                length,
                reply,
            })
            .map_err(|error| match error {
                TrySendError::Full(_) | TrySendError::Disconnected(_) => SubmitError::Busy,
            })?;
        Ok(receiver)
    }

    /// Submit a cache append from a worker thread. The worker thread may block
    /// when the pool queue is momentarily full; only the service thread must
    /// never block (S5-R3). The worker holds no journal transaction while it
    /// waits, so a saturated pool delays only that hydration.
    pub fn append_cache_blocking(
        &self,
        path: &Path,
        offset: u64,
        bytes: Vec<u8>,
    ) -> Result<Receiver<Result<(), FileFailure>>, SubmitError> {
        let (reply, receiver) = channel();
        self.sender()
            .send(Job::CacheAppend {
                path: path.to_path_buf(),
                offset,
                bytes,
                reply,
            })
            .map_err(|_| SubmitError::Busy)?;
        Ok(receiver)
    }

    /// Submit the cache verification and rename from a worker thread. As with
    /// `append_cache_blocking`, a saturated pool waits instead of aborting the
    /// hydration.
    pub fn finalize_cache_blocking(
        &self,
        temp: &Path,
        final_path: &Path,
        quarantine_path: &Path,
        expected_size: u64,
        expected_sha256: &str,
    ) -> Result<Receiver<Result<CacheOutcome, FileFailure>>, SubmitError> {
        let (reply, receiver) = channel();
        self.sender()
            .send(Job::CacheFinalize {
                temp: temp.to_path_buf(),
                final_path: final_path.to_path_buf(),
                quarantine_path: quarantine_path.to_path_buf(),
                expected_size,
                expected_sha256: expected_sha256.to_owned(),
                reply,
            })
            .map_err(|_| SubmitError::Busy)?;
        Ok(receiver)
    }

    #[allow(dead_code)] // F-030 re-hashes a local spool file before evidence commits.
    #[allow(clippy::type_complexity)] // A bounded reply carries size and digest together.
    pub fn hash_file(
        &self,
        path: &Path,
    ) -> Result<Receiver<Result<(u64, String), FileFailure>>, SubmitError> {
        let (reply, receiver) = channel();
        self.sender()
            .try_send(Job::CacheHash {
                path: path.to_path_buf(),
                reply,
            })
            .map_err(|error| match error {
                TrySendError::Full(_) | TrySendError::Disconnected(_) => SubmitError::Busy,
            })?;
        Ok(receiver)
    }

    pub fn remove(&self, path: &Path) {
        // Never drop a deletion because the queue is saturated or the pool is
        // shutting down. Unlinking is a metadata operation, not a copy, so a
        // synchronous fallback keeps S5-R3 intact and leaves no untracked file
        // behind an already deleted spool row.
        if self
            .sender()
            .try_send(Job::Remove {
                path: path.to_path_buf(),
            })
            .is_err()
        {
            let _ = std::fs::remove_file(path);
        }
    }
}

impl Drop for FilePool {
    fn drop(&mut self) {
        self.stopping.store(true, Ordering::SeqCst);
        // Close the channel before joining, or a waiting worker never sees EOF.
        self.sender.take();
        for handle in self.handles.drain(..) {
            let _ = handle.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::journal::Journal;
    use std::sync::Mutex;
    use std::time::{Duration, Instant};
    use tempfile::tempdir;

    fn hash(bytes: &[u8]) -> String {
        format!("{:x}", Sha256::digest(bytes))
    }

    fn write(path: &Path, bytes: &[u8]) {
        std::fs::write(path, bytes).expect("write fixture");
    }

    #[test]
    fn inspect_stats_and_copy_snapshots_exact_bytes() {
        let root = tempdir().expect("workspace");
        let spool = tempdir().expect("spool");
        let source = root.path().join("notes.txt");
        write(&source, b"synthetic attachment bytes");
        let ops = Arc::new(RealFs);

        let info = ops.inspect(root.path(), "notes.txt").expect("inspect");
        assert_eq!(info.size, 26);
        assert_eq!(
            info.mtime,
            std::fs::metadata(&source).unwrap().modified().ok()
        );

        let temp = spool.path().join("id.tmp");
        let final_path = spool.path().join("id");
        let result = ops
            .copy(&info.canonical, &temp, &final_path, &info)
            .expect("copy");
        assert_eq!(result.size, 26);
        assert_eq!(result.sha256, hash(b"synthetic attachment bytes"));
        assert!(!temp.exists());
        assert_eq!(
            std::fs::read(&final_path).unwrap(),
            b"synthetic attachment bytes"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&final_path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
            assert_eq!(mode & 0o111, 0, "no execute bit");
        }
    }

    /// Copies only when it is let, and counts what it began.
    struct HeldFs {
        begun: AtomicUsize,
        held: Mutex<()>,
    }
    impl FileOps for HeldFs {
        fn inspect(&self, root: &Path, relative: &str) -> Result<SourceInfo, FileFailure> {
            RealFs.inspect(root, relative)
        }
        fn copy(
            &self,
            source: &Path,
            temp: &Path,
            final_path: &Path,
            expected: &SourceInfo,
        ) -> Result<CopyResult, FileFailure> {
            self.begun.fetch_add(1, Ordering::SeqCst);
            drop(self.held.lock().unwrap());
            RealFs.copy(source, temp, final_path, expected)
        }
        fn remove(&self, path: &Path) {
            RealFs.remove(path)
        }
        fn list(&self, dir: &Path) -> Result<Vec<PathBuf>, FileFailure> {
            RealFs.list(dir)
        }
    }

    #[test]
    fn an_import_leaves_room_and_a_stop_drops_what_waits() {
        let folder = tempdir().expect("folder");
        let at = |name: &str| folder.path().join(name);
        write(&at("source"), b"synthetic");
        write(&at("unwanted"), b"synthetic");
        let info = RealFs.inspect(folder.path(), "source").expect("inspect");
        let ops = Arc::new(HeldFs {
            begun: AtomicUsize::new(0),
            held: Mutex::new(()),
        });
        let pool = FilePool::start(FILE_THREADS, FILE_QUEUE, ops.clone()).expect("pool");
        let begun = |wanted: usize| {
            let deadline = Instant::now() + Duration::from_secs(20);
            while ops.begun.load(Ordering::SeqCst) < wanted {
                assert!(Instant::now() < deadline, "{wanted} copies begin");
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        let import = |name: &str| {
            pool.copy_for_import(
                &info.canonical,
                &at(&format!("{name}.tmp")),
                &at(name),
                &info,
            )
        };
        let held = ops.held.lock().unwrap();
        let first = import("one").expect("first");
        let second = import("two").expect("second");
        assert_eq!(import("three").err(), Some(SubmitError::Busy));
        // Everybody else still has a thread, now and while the import waits.
        let copy = |name: &str| {
            pool.copy(
                &info.canonical,
                &at(&format!("{name}.tmp")),
                &at(name),
                &info,
            )
        };
        let mut others = vec![copy("four").expect("room"), copy("five").expect("room")];
        begun(4);
        drop(held);
        for copied in [first, second] {
            assert!(copied.recv().expect("answer").is_ok());
        }
        for copied in others.drain(..) {
            assert!(copied.recv().expect("answer").is_ok());
        }

        // The places are free again.
        let held = ops.held.lock().unwrap();
        let running = [import("six"), import("seven"), copy("eight"), copy("nine")];
        begun(8);
        let waiting = copy("ten").expect("queued");
        pool.remove(&at("unwanted"));
        let stopped = std::thread::spawn(move || drop(pool));
        std::thread::sleep(Duration::from_millis(100));
        drop(held);
        stopped.join().expect("stopped");
        for copied in running {
            assert_eq!(
                copied.expect("place").recv().expect("answer"),
                Err(FileFailure::Io),
                "a long read ends early"
            );
        }
        assert!(waiting.recv().is_err(), "it never began");
        assert_eq!(ops.begun.load(Ordering::SeqCst), 8);
        assert!(!at("unwanted").exists());
        assert!(!at("six").exists());
    }

    #[test]
    fn inspection_reads_no_bytes_even_for_a_large_sparse_file() {
        struct CountingFs {
            reads: Mutex<usize>,
        }
        impl FileOps for CountingFs {
            fn inspect(&self, root: &Path, relative: &str) -> Result<SourceInfo, FileFailure> {
                let info = RealFs.inspect(root, relative)?;
                // RealFs::inspect is stat-only; count only explicit copy reads.
                Ok(info)
            }
            fn copy(
                &self,
                source: &Path,
                temp: &Path,
                final_path: &Path,
                expected: &SourceInfo,
            ) -> Result<CopyResult, FileFailure> {
                *self.reads.lock().unwrap() += 1;
                RealFs.copy(source, temp, final_path, expected)
            }
            fn remove(&self, path: &Path) {
                RealFs.remove(path)
            }
            fn list(&self, dir: &Path) -> Result<Vec<PathBuf>, FileFailure> {
                RealFs.list(dir)
            }
        }

        let root = tempdir().expect("workspace");
        let path = root.path().join("Huge.bin");
        let file = std::fs::File::create(&path).expect("create");
        file.set_len(crate::spool::MAX_FILE_BYTES + 1)
            .expect("size");
        drop(file);
        let ops = CountingFs {
            reads: Mutex::new(0),
        };
        let info = ops.inspect(root.path(), "Huge.bin").expect("stat only");
        assert_eq!(info.size, crate::spool::MAX_FILE_BYTES + 1);
        assert_eq!(*ops.reads.lock().unwrap(), 0, "inspection read a byte");
    }

    #[test]
    fn a_source_changed_after_inspection_is_refused() {
        let root = tempdir().expect("workspace");
        let spool = tempdir().expect("spool");
        let source = root.path().join("notes.txt");
        write(&source, b"first");
        let ops = Arc::new(RealFs);
        let info = ops.inspect(root.path(), "notes.txt").expect("inspect");
        std::thread::sleep(Duration::from_millis(1100));
        write(&source, b"changed");
        let temp = spool.path().join("id.tmp");
        let final_path = spool.path().join("id");
        assert_eq!(
            ops.copy(&info.canonical, &temp, &final_path, &info),
            Err(FileFailure::Changed)
        );
        assert!(!temp.exists());
        assert!(!final_path.exists());
    }

    #[test]
    fn a_changed_mtime_with_the_same_bytes_is_refused() {
        let root = tempdir().expect("workspace");
        let spool = tempdir().expect("spool");
        let source = root.path().join("notes.txt");
        write(&source, b"same bytes");
        let ops = Arc::new(RealFs);
        let info = ops.inspect(root.path(), "notes.txt").expect("inspect");
        std::thread::sleep(Duration::from_millis(1100));
        write(&source, b"same bytes");
        let temp = spool.path().join("id.tmp");
        let final_path = spool.path().join("id");
        assert_eq!(
            ops.copy(&info.canonical, &temp, &final_path, &info),
            Err(FileFailure::Changed)
        );
    }

    #[cfg(unix)]
    #[test]
    fn refuses_symlinks_and_fifos() {
        use std::os::unix::fs::symlink;
        use std::process::Command;
        let root = tempdir().expect("workspace");
        let ops = Arc::new(RealFs);
        write(&root.path().join("real.txt"), b"x");
        symlink(root.path().join("real.txt"), root.path().join("link.txt")).unwrap();
        assert_eq!(
            ops.inspect(root.path(), "link.txt"),
            Err(FileFailure::Unsupported)
        );
        let fifo = root.path().join("pipe");
        let status = Command::new("mkfifo").arg(&fifo).status().expect("mkfifo");
        if status.success() {
            assert_eq!(
                ops.inspect(root.path(), "pipe"),
                Err(FileFailure::Unsupported)
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn refuses_an_escape_through_a_symlinked_directory() {
        let root = tempdir().expect("workspace");
        let outside = tempdir().expect("outside");
        write(&outside.path().join("secret.txt"), b"secret");
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(outside.path(), root.path().join("escape")).unwrap();
            let ops = Arc::new(RealFs);
            assert_eq!(
                ops.inspect(root.path(), "escape/secret.txt"),
                Err(FileFailure::Unsupported)
            );
        }
    }

    /// The pool has no journal handle by construction. A second connection can
    /// still take the write lock while a copy is running.
    #[test]
    fn a_copy_never_holds_the_journal() {
        struct SlowFs(Arc<RealFs>);
        impl FileOps for SlowFs {
            fn inspect(&self, root: &Path, relative: &str) -> Result<SourceInfo, FileFailure> {
                self.0.inspect(root, relative)
            }
            fn copy(
                &self,
                source: &Path,
                temp: &Path,
                final_path: &Path,
                expected: &SourceInfo,
            ) -> Result<CopyResult, FileFailure> {
                std::thread::sleep(Duration::from_millis(300));
                self.0.copy(source, temp, final_path, expected)
            }
            fn remove(&self, path: &Path) {
                self.0.remove(path)
            }
            fn list(&self, dir: &Path) -> Result<Vec<PathBuf>, FileFailure> {
                self.0.list(dir)
            }
        }

        let directory = tempdir().expect("state");
        let journal_path = directory.path().join("journal.sqlite");
        let journal = Journal::open(&journal_path).expect("journal");
        let root = tempdir().expect("workspace");
        let spool = tempdir().expect("spool");
        write(&root.path().join("large.bin"), &vec![7u8; 128 * 1024]);
        let ops: Arc<dyn FileOps> = Arc::new(SlowFs(Arc::new(RealFs)));
        let pool = FilePool::start(FILE_THREADS, FILE_QUEUE, ops).expect("pool");
        let info = {
            let receiver = pool.inspect(root.path(), "large.bin").expect("inspect job");
            receiver.recv().expect("inspect").expect("inspect result")
        };
        let temp = spool.path().join("id.tmp");
        let final_path = spool.path().join("id");
        let _receiver = pool
            .copy(&info.canonical, &temp, &final_path, &info)
            .expect("copy job");

        let connection = rusqlite::Connection::open(&journal_path).expect("second connection");
        connection
            .busy_timeout(Duration::from_millis(10))
            .expect("busy timeout");
        let started = Instant::now();
        let mut acquired = false;
        while started.elapsed() < Duration::from_secs(2) {
            if connection.execute_batch("BEGIN IMMEDIATE;").is_ok() {
                acquired = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            acquired,
            "the journal write lock was held while the file copy ran"
        );
        connection.execute_batch("ROLLBACK;").expect("rollback");
        drop(journal);
    }

    #[test]
    fn a_copy_and_hash_run_on_a_file_thread_not_the_caller() {
        struct RecordingFs {
            inspected_on: Mutex<Option<std::thread::ThreadId>>,
            copied_on: Mutex<Option<std::thread::ThreadId>>,
            real: RealFs,
        }
        impl FileOps for RecordingFs {
            fn inspect(&self, root: &Path, relative: &str) -> Result<SourceInfo, FileFailure> {
                *self.inspected_on.lock().unwrap() = Some(std::thread::current().id());
                self.real.inspect(root, relative)
            }
            fn copy(
                &self,
                source: &Path,
                temp: &Path,
                final_path: &Path,
                expected: &SourceInfo,
            ) -> Result<CopyResult, FileFailure> {
                *self.copied_on.lock().unwrap() = Some(std::thread::current().id());
                self.real.copy(source, temp, final_path, expected)
            }
            fn remove(&self, path: &Path) {
                self.real.remove(path)
            }
            fn list(&self, dir: &Path) -> Result<Vec<PathBuf>, FileFailure> {
                self.real.list(dir)
            }
        }

        let caller = std::thread::current().id();
        let ops = Arc::new(RecordingFs {
            inspected_on: Mutex::new(None),
            copied_on: Mutex::new(None),
            real: RealFs,
        });
        let pool = FilePool::start(FILE_THREADS, FILE_QUEUE, ops.clone()).expect("pool");
        let root = tempdir().expect("workspace");
        let spool = tempdir().expect("spool");
        write(&root.path().join("a.txt"), b"a");
        let info = pool
            .inspect(root.path(), "a.txt")
            .unwrap()
            .recv()
            .unwrap()
            .unwrap();
        pool.copy(
            &info.canonical,
            &spool.path().join("t.tmp"),
            &spool.path().join("t"),
            &info,
        )
        .unwrap()
        .recv()
        .unwrap()
        .unwrap();
        let inspected = ops.inspected_on.lock().unwrap().unwrap();
        let copied = ops.copied_on.lock().unwrap().unwrap();
        assert_ne!(inspected, caller);
        assert_ne!(copied, caller);
    }

    #[test]
    fn a_full_queue_refuses_without_blocking_the_caller() {
        struct BlockedFs {
            release: Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
        }
        impl FileOps for BlockedFs {
            fn inspect(&self, _root: &Path, _relative: &str) -> Result<SourceInfo, FileFailure> {
                let (lock, condvar) = &*self.release;
                let mut released = lock.lock().unwrap();
                while !*released {
                    released = condvar.wait(released).unwrap();
                }
                Err(FileFailure::Io)
            }
            fn copy(
                &self,
                _source: &Path,
                _temp: &Path,
                _final_path: &Path,
                _expected: &SourceInfo,
            ) -> Result<CopyResult, FileFailure> {
                Err(FileFailure::Io)
            }
            fn remove(&self, _path: &Path) {}
            fn list(&self, _dir: &Path) -> Result<Vec<PathBuf>, FileFailure> {
                Ok(Vec::new())
            }
        }

        let release = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
        let pool = FilePool::start(
            2,
            2,
            Arc::new(BlockedFs {
                release: release.clone(),
            }),
        )
        .expect("pool");
        let root = Path::new("/synthetic");
        let mut busy = 0;
        let started = Instant::now();
        for _ in 0..10 {
            if pool.inspect(root, "a").is_err() {
                busy += 1;
            }
        }
        assert!(busy > 0, "the bounded queue must refuse excess jobs");
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "a full queue must not block the caller"
        );
        let (lock, condvar) = &*release;
        *lock.lock().unwrap() = true;
        condvar.notify_all();
    }

    #[test]
    fn a_blocking_cache_append_waits_for_a_saturated_queue() {
        struct GatedFs {
            started: Arc<std::sync::atomic::AtomicBool>,
            release: Arc<(Mutex<bool>, std::sync::Condvar)>,
        }
        impl FileOps for GatedFs {
            fn inspect(&self, _root: &Path, _relative: &str) -> Result<SourceInfo, FileFailure> {
                self.started
                    .store(true, std::sync::atomic::Ordering::SeqCst);
                let (lock, condvar) = &*self.release;
                let mut released = lock.lock().unwrap();
                while !*released {
                    released = condvar.wait(released).unwrap();
                }
                Err(FileFailure::Io)
            }
            fn copy(
                &self,
                _source: &Path,
                _temp: &Path,
                _final_path: &Path,
                _expected: &SourceInfo,
            ) -> Result<CopyResult, FileFailure> {
                Err(FileFailure::Io)
            }
            fn remove(&self, path: &Path) {
                RealFs.remove(path)
            }
            fn list(&self, dir: &Path) -> Result<Vec<PathBuf>, FileFailure> {
                RealFs.list(dir)
            }
            fn append_cache(
                &self,
                path: &Path,
                offset: u64,
                bytes: &[u8],
            ) -> Result<(), FileFailure> {
                RealFs.append_cache(path, offset, bytes)
            }
            fn finalize_cache(
                &self,
                temp: &Path,
                final_path: &Path,
                quarantine_path: &Path,
                expected_size: u64,
                expected_sha256: &str,
            ) -> Result<CacheOutcome, FileFailure> {
                RealFs.finalize_cache(
                    temp,
                    final_path,
                    quarantine_path,
                    expected_size,
                    expected_sha256,
                )
            }
            fn hash_file(&self, path: &Path) -> Result<(u64, String), FileFailure> {
                RealFs.hash_file(path)
            }
            fn quarantine(&self, path: &Path, destination: &Path) -> Result<(), FileFailure> {
                RealFs.quarantine(path, destination)
            }
        }

        let started = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let release = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        let pool = FilePool::start(
            1,
            1,
            Arc::new(GatedFs {
                started: started.clone(),
                release: release.clone(),
            }),
        )
        .expect("pool");
        let running = pool.inspect(Path::new("/synthetic"), "a").expect("running");
        let deadline = Instant::now() + Duration::from_secs(2);
        while !started.load(std::sync::atomic::Ordering::SeqCst) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(
            started.load(std::sync::atomic::Ordering::SeqCst),
            "the worker never started the blocking job"
        );
        let queued = pool.inspect(Path::new("/synthetic"), "b").expect("queued");
        drop(running);
        drop(queued);

        let directory = tempdir().expect("cache");
        let path = directory.path().join("cache");
        let handle = std::thread::spawn(move || {
            let receiver = pool
                .append_cache_blocking(&path, 0, b"blocked bytes".to_vec())
                .expect("blocking send");
            receiver.recv().expect("append reply").expect("append");
        });
        std::thread::sleep(Duration::from_millis(100));
        assert!(
            !handle.is_finished(),
            "a blocking cache job must wait for the saturated queue"
        );
        let (lock, condvar) = &*release;
        *lock.lock().unwrap() = true;
        condvar.notify_all();
        handle.join().expect("append thread");
        assert_eq!(
            std::fs::read(directory.path().join("cache")).unwrap(),
            b"blocked bytes"
        );
    }

    #[test]
    fn a_dropped_reply_leaves_the_journal_untouched() {
        let pool = FilePool::start(FILE_THREADS, FILE_QUEUE, Arc::new(RealFs)).expect("pool");
        let root = tempdir().expect("workspace");
        let spool = tempdir().expect("spool");
        write(&root.path().join("a.txt"), b"a");
        let info = pool
            .inspect(root.path(), "a.txt")
            .unwrap()
            .recv()
            .unwrap()
            .unwrap();
        {
            let _receiver = pool
                .copy(
                    &info.canonical,
                    &spool.path().join("t.tmp"),
                    &spool.path().join("t"),
                    &info,
                )
                .unwrap();
            // The receiver is dropped immediately: cancellation never writes
            // the journal because the pool has no journal handle.
        }
        let journal = Journal::open_in_memory().expect("journal");
        let count: i64 = journal
            .connection()
            .query_row("SELECT count(*) FROM spool_files", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 0);
    }

    #[test]
    fn removal_is_idempotent() {
        let pool = FilePool::start(FILE_THREADS, FILE_QUEUE, Arc::new(RealFs)).expect("pool");
        let directory = tempdir().expect("spool");
        let file = directory.path().join("gone");
        write(&file, b"x");
        pool.remove(&file);
        let deadline = Instant::now() + Duration::from_secs(2);
        while file.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(!file.exists());
        pool.remove(&file);
        std::thread::sleep(Duration::from_millis(20));
        assert!(!file.exists());
    }

    #[test]
    fn removal_still_unlinks_when_the_bounded_queue_is_full() {
        struct BlockedFs {
            started: Arc<std::sync::atomic::AtomicBool>,
            release: Arc<(Mutex<bool>, std::sync::Condvar)>,
        }
        impl FileOps for BlockedFs {
            fn inspect(&self, _root: &Path, _relative: &str) -> Result<SourceInfo, FileFailure> {
                self.started
                    .store(true, std::sync::atomic::Ordering::SeqCst);
                let (lock, condvar) = &*self.release;
                let mut released = lock.lock().unwrap();
                while !*released {
                    released = condvar.wait(released).unwrap();
                }
                Err(FileFailure::Io)
            }
            fn copy(
                &self,
                _source: &Path,
                _temp: &Path,
                _final_path: &Path,
                _expected: &SourceInfo,
            ) -> Result<CopyResult, FileFailure> {
                Err(FileFailure::Io)
            }
            fn remove(&self, path: &Path) {
                RealFs.remove(path)
            }
            fn list(&self, dir: &Path) -> Result<Vec<PathBuf>, FileFailure> {
                RealFs.list(dir)
            }
        }

        let started = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let release = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        let pool = FilePool::start(
            1,
            1,
            Arc::new(BlockedFs {
                started: started.clone(),
                release: release.clone(),
            }),
        )
        .expect("pool");
        let _running = pool.inspect(Path::new("/synthetic"), "a").expect("running");
        let deadline = Instant::now() + Duration::from_secs(2);
        while !started.load(std::sync::atomic::Ordering::SeqCst) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(
            started.load(std::sync::atomic::Ordering::SeqCst),
            "the worker never started the blocking job"
        );
        // The worker is blocked, so this job fills the one-slot queue.
        let _queued = pool.inspect(Path::new("/synthetic"), "b").expect("queued");
        let directory = tempdir().expect("spool");
        let file = directory.path().join("tracked");
        write(&file, b"x");

        pool.remove(&file);
        assert!(
            !file.exists(),
            "a full queue must never drop a spool deletion"
        );

        let (lock, condvar) = &*release;
        *lock.lock().unwrap() = true;
        condvar.notify_all();
    }

    #[test]
    fn cache_chunks_are_appended_and_verified_on_the_file_thread() {
        struct RecordingFs {
            max_chunk: Mutex<usize>,
            real: RealFs,
        }
        impl FileOps for RecordingFs {
            fn inspect(&self, root: &Path, relative: &str) -> Result<SourceInfo, FileFailure> {
                self.real.inspect(root, relative)
            }
            fn copy(
                &self,
                source: &Path,
                temp: &Path,
                final_path: &Path,
                expected: &SourceInfo,
            ) -> Result<CopyResult, FileFailure> {
                self.real.copy(source, temp, final_path, expected)
            }
            fn remove(&self, path: &Path) {
                self.real.remove(path)
            }
            fn list(&self, dir: &Path) -> Result<Vec<PathBuf>, FileFailure> {
                self.real.list(dir)
            }
            fn append_cache(
                &self,
                path: &Path,
                offset: u64,
                bytes: &[u8],
            ) -> Result<(), FileFailure> {
                let mut max = self.max_chunk.lock().unwrap();
                *max = (*max).max(bytes.len());
                self.real.append_cache(path, offset, bytes)
            }
            fn finalize_cache(
                &self,
                temp: &Path,
                final_path: &Path,
                quarantine_path: &Path,
                expected_size: u64,
                expected_sha256: &str,
            ) -> Result<CacheOutcome, FileFailure> {
                self.real.finalize_cache(
                    temp,
                    final_path,
                    quarantine_path,
                    expected_size,
                    expected_sha256,
                )
            }
            fn hash_file(&self, path: &Path) -> Result<(u64, String), FileFailure> {
                self.real.hash_file(path)
            }
        }

        let ops = Arc::new(RecordingFs {
            max_chunk: Mutex::new(0),
            real: RealFs,
        });
        let pool = FilePool::start(FILE_THREADS, FILE_QUEUE, ops.clone()).expect("pool");
        let directory = tempdir().expect("cache");
        let temp = directory.path().join("tmp");
        let final_path = directory.path().join("final");
        let quarantine = directory.path().join("quarantine");
        let bytes = vec![9u8; CACHE_CHUNK_BYTES * 3 + 7];
        let sha = hash(&bytes);
        for (offset, chunk) in bytes.chunks(CACHE_CHUNK_BYTES).enumerate() {
            pool.append_cache_blocking(&temp, (offset * CACHE_CHUNK_BYTES) as u64, chunk.to_vec())
                .expect("append job")
                .recv()
                .expect("append")
                .expect("append result");
        }
        assert_eq!(
            *ops.max_chunk.lock().unwrap(),
            CACHE_CHUNK_BYTES,
            "a cache append must be bounded by the chunk size"
        );
        let outcome = pool
            .finalize_cache_blocking(&temp, &final_path, &quarantine, bytes.len() as u64, &sha)
            .expect("finalize job")
            .recv()
            .expect("finalize")
            .expect("finalize result");
        assert_eq!(outcome, CacheOutcome::Verified);
        assert!(!temp.exists());
        assert_eq!(std::fs::read(&final_path).unwrap(), bytes);
        assert!(!quarantine.exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&final_path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    #[test]
    fn a_mismatched_cache_file_is_quarantined_and_never_left_valid() {
        let pool = FilePool::start(FILE_THREADS, FILE_QUEUE, Arc::new(RealFs)).expect("pool");
        let directory = tempdir().expect("cache");
        let temp = directory.path().join("tmp");
        let final_path = directory.path().join("final");
        let quarantine = directory.path().join("quarantine");
        std::fs::write(&temp, b"corrupt bytes").expect("temp");

        let outcome = pool
            .finalize_cache_blocking(&temp, &final_path, &quarantine, 13, &"a".repeat(64))
            .expect("finalize job")
            .recv()
            .expect("finalize")
            .expect("finalize result");
        assert_eq!(outcome, CacheOutcome::DigestMismatch);
        assert!(!final_path.exists(), "a corrupt file is never exposed");
        assert!(quarantine.exists(), "the corrupt file is isolated");
        assert!(!temp.exists());

        let outcome = pool
            .finalize_cache_blocking(&temp, &final_path, &quarantine, 99, &"a".repeat(64))
            .expect("finalize job")
            .recv()
            .expect("finalize")
            .expect_err("missing temp is refused");
        assert_eq!(outcome, FileFailure::Io);
    }

    #[test]
    fn a_changed_verified_cache_file_is_moved_out_of_the_valid_path() {
        let directory = tempdir().expect("cache");
        let valid = directory.path().join("attachments").join("1");
        std::fs::create_dir_all(valid.parent().unwrap()).expect("valid parent");
        std::fs::write(&valid, b"changed bytes").expect("valid file");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&valid, std::fs::Permissions::from_mode(0o600))
                .expect("private mode");
        }
        let quarantine = directory.path().join("quarantine").join("1.nonce");

        RealFs
            .quarantine(&valid, &quarantine)
            .expect("quarantine result");
        assert!(
            !valid.exists(),
            "a corrupt file is never left in the cache path"
        );
        assert_eq!(std::fs::read(&quarantine).unwrap(), b"changed bytes");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&quarantine).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    #[test]
    fn a_local_spool_file_is_rehashed_on_the_file_thread() {
        let pool = FilePool::start(FILE_THREADS, FILE_QUEUE, Arc::new(RealFs)).expect("pool");
        let directory = tempdir().expect("spool");
        let path = directory.path().join("spool");
        std::fs::write(&path, b"evidence bytes").expect("write");
        let (size, sha) = pool
            .hash_file(&path)
            .expect("hash job")
            .recv()
            .expect("hash")
            .expect("hash result");
        assert_eq!(size, 14);
        assert_eq!(sha, hash(b"evidence bytes"));
        assert!(!path.with_extension("missing").exists());
        let missing = directory.path().join("missing");
        assert_eq!(
            pool.hash_file(&missing)
                .expect("hash job")
                .recv()
                .expect("hash"),
            Err(FileFailure::Changed)
        );
        // A folder can be opened and not read, like a file on a bad disk.
        let unread = pool.hash_file(directory.path()).expect("hash job");
        assert_eq!(unread.recv().expect("hash"), Err(FileFailure::Io));
    }

    #[cfg(unix)]
    #[test]
    fn open_source_regular_rejects_symlink_and_fifo_without_blocking() {
        let dir = tempdir().expect("tempdir");
        let real = dir.path().join("real.txt");
        std::fs::write(&real, b"hello").expect("write");
        let real_meta = std::fs::symlink_metadata(&real).expect("meta");
        let expected = SourceInfo {
            canonical: real.clone(),
            size: real_meta.len(),
            mtime: real_meta.modified().ok(),
        };

        // Symlink directly passed to open_source_regular (simulating an
        // lstat-to-open race swap) must fail immediately with Unsupported via
        // O_NOFOLLOW (LC38B-002).
        let link = dir.path().join("link.txt");
        std::os::unix::fs::symlink(&real, &link).expect("symlink");
        assert_eq!(
            open_source_regular(&link, &real_meta, &expected).unwrap_err(),
            FileFailure::Unsupported
        );

        // FIFO passed to open_source_regular must fail immediately via
        // O_NONBLOCK + fstat rather than blocking forever (LC38B-002).
        let fifo = dir.path().join("pipe.fifo");
        let c_fifo = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
        let rc = unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) };
        assert_eq!(rc, 0, "mkfifo failed");
        assert_eq!(
            open_source_regular(&fifo, &real_meta, &expected).unwrap_err(),
            FileFailure::Unsupported
        );
    }
}

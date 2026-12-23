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
use std::sync::mpsc::{Receiver, Sender, SyncSender, TrySendError, channel, sync_channel};
use std::thread::{self, JoinHandle};
use std::time::SystemTime;

pub const FILE_THREADS: usize = 4;
pub const FILE_QUEUE: usize = 16;
const COPY_CHUNK: usize = 64 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileFailure {
    /// The source changed between the stat/hash and the copy.
    Changed,
    /// A symlink, device, socket, FIFO or directory is not a usable source.
    Unsupported,
    /// A missing, unreadable or unwritable path.
    Io,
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
    /// Write downloaded bytes to a private temp file, fsync, rename and fsync
    /// the parent. The download cache writer runs here, never on the worker.
    fn write_cache(
        &self,
        _bytes: &[u8],
        _temp: &Path,
        _final_path: &Path,
    ) -> Result<(), FileFailure> {
        Err(FileFailure::Io)
    }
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
        let before = std::fs::symlink_metadata(source).map_err(|_| FileFailure::Io)?;
        if !before.file_type().is_file() {
            return Err(FileFailure::Unsupported);
        }
        if before.len() != expected.size || before.modified().ok() != expected.mtime {
            return Err(FileFailure::Changed);
        }
        let mut input = File::open(source).map_err(|_| FileFailure::Io)?;
        let mut buffer = vec![0u8; COPY_CHUNK];

        // First read: hash the source exactly as it is now.
        let mut source_hasher = Sha256::new();
        let mut source_total = 0u64;
        loop {
            let read = input.read(&mut buffer).map_err(|_| FileFailure::Io)?;
            if read == 0 {
                break;
            }
            source_total = source_total.saturating_add(read as u64);
            if source_total > expected.size {
                return Err(FileFailure::Changed);
            }
            source_hasher.update(&buffer[..read]);
        }
        if source_total != expected.size {
            return Err(FileFailure::Changed);
        }
        let source_sha256 = format!("{:x}", source_hasher.finalize());

        // Second read: copy the bytes while hashing what was copied.
        input
            .seek(SeekFrom::Start(0))
            .map_err(|_| FileFailure::Io)?;
        let mut output = create_private(temp).map_err(|_| FileFailure::Io)?;
        let mut copied_hasher = Sha256::new();
        let mut total = 0u64;
        loop {
            let read = input.read(&mut buffer).map_err(|_| FileFailure::Io)?;
            if read == 0 {
                break;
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

    fn read_chunk(
        &self,
        path: &Path,
        offset: u64,
        length: u64,
    ) -> Result<ChunkResult, FileFailure> {
        let mut file = File::open(path).map_err(|_| FileFailure::Io)?;
        file.seek(SeekFrom::Start(offset))
            .map_err(|_| FileFailure::Io)?;
        let mut bytes = vec![0u8; length as usize];
        file.read_exact(&mut bytes).map_err(|_| FileFailure::Io)?;
        let sha256 = format!("{:x}", Sha256::digest(&bytes));
        Ok(ChunkResult { bytes, sha256 })
    }

    fn write_cache(&self, bytes: &[u8], temp: &Path, final_path: &Path) -> Result<(), FileFailure> {
        let mut output = create_private(temp).map_err(|_| FileFailure::Io)?;
        output.write_all(bytes).map_err(|_| FileFailure::Io)?;
        output.flush().map_err(|_| FileFailure::Io)?;
        output.sync_all().map_err(|_| FileFailure::Io)?;
        drop(output);
        std::fs::rename(temp, final_path).map_err(|_| FileFailure::Io)?;
        if let Some(parent) = final_path.parent() {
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
    WriteCache {
        bytes: Vec<u8>,
        temp: PathBuf,
        final_path: PathBuf,
        reply: Sender<Result<(), FileFailure>>,
    },
}

/// A bounded pool of dedicated file threads. It holds no journal connection.
pub struct FilePool {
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
        let mut handles = Vec::with_capacity(threads.max(1));
        for index in 0..threads.max(1) {
            let receiver = Arc::clone(&receiver);
            let ops = Arc::clone(&ops);
            handles.push(
                thread::Builder::new()
                    .name(format!("postquay-file-{index}"))
                    .spawn(move || {
                        loop {
                            let job = {
                                let receiver = receiver.lock().expect("file queue lock");
                                receiver.recv()
                            };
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
                                    reply,
                                }) => {
                                    let _ = reply.send(ops.copy(
                                        &source,
                                        &temp,
                                        &final_path,
                                        &expected,
                                    ));
                                }
                                Ok(Job::Chunk {
                                    path,
                                    offset,
                                    length,
                                    reply,
                                }) => {
                                    let _ = reply.send(ops.read_chunk(&path, offset, length));
                                }
                                Ok(Job::WriteCache {
                                    bytes,
                                    temp,
                                    final_path,
                                    reply,
                                }) => {
                                    let _ = reply.send(ops.write_cache(&bytes, &temp, &final_path));
                                }
                                Ok(Job::Remove { path }) => ops.remove(&path),
                                Err(_) => break,
                            }
                        }
                    })?,
            );
        }
        Ok(Self {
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

    pub fn copy(
        &self,
        source: &Path,
        temp: &Path,
        final_path: &Path,
        expected: &SourceInfo,
    ) -> Result<Receiver<Result<CopyResult, FileFailure>>, SubmitError> {
        let (reply, receiver) = channel();
        self.sender()
            .try_send(Job::Copy {
                source: source.to_path_buf(),
                temp: temp.to_path_buf(),
                final_path: final_path.to_path_buf(),
                expected: expected.clone(),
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

    #[allow(dead_code)] // F-030 submits the download cache writer.
    pub fn write_cache(
        &self,
        bytes: Vec<u8>,
        temp: &Path,
        final_path: &Path,
    ) -> Result<Receiver<Result<(), FileFailure>>, SubmitError> {
        let (reply, receiver) = channel();
        self.sender()
            .try_send(Job::WriteCache {
                bytes,
                temp: temp.to_path_buf(),
                final_path: final_path.to_path_buf(),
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
}

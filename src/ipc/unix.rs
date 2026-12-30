//! Unix transport, peer UID checks and private state helpers.

use super::{Error, IO_TIMEOUT, LOCK_FILE, Result, SOCKET_FILE};
use sha2::{Digest, Sha256};
use std::fs::{DirBuilder, File, OpenOptions};
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener as StdListener, UnixStream};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

#[cfg(target_os = "macos")]
const MAX_SOCKET_PATH: usize = 103;
#[cfg(not(target_os = "macos"))]
const MAX_SOCKET_PATH: usize = 107;

/// The longest single wait inside one read. macOS now and then does not wake a
/// reader when its peer closes, so one long wait would run to its timeout with
/// the whole message already received. Looking again always finds it.
const READ_SLICE: Duration = Duration::from_millis(100);

#[cfg(target_os = "linux")]
const NO_SIGNAL: libc::c_int = libc::MSG_NOSIGNAL;
/// The standard library has already turned the signal off for its sockets here.
#[cfg(not(target_os = "linux"))]
const NO_SIGNAL: libc::c_int = 0;

pub struct Connection {
    stream: UnixStream,
    read_timeout: Duration,
    /// A service reads requests: each must arrive in full within the timeout.
    accepted: bool,
    /// Dropped with the connection.
    kept: Option<Box<dyn Send>>,
}

/// Read to the end of the stream. The timeout covers each wait for more data,
/// however often the reader itself gives up waiting. With `whole` it covers the
/// message, so a client that sends a byte now and then cannot hold up a service.
fn read_message(
    reader: &mut impl Read,
    limit: usize,
    timeout: Duration,
    whole: bool,
) -> Result<Vec<u8>> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 8192];
    let mut waiting_since = Instant::now();
    loop {
        match reader.read(&mut chunk) {
            Ok(0) => return Ok(buffer),
            Ok(count) => {
                buffer.extend_from_slice(&chunk[..count]);
                if buffer.len() > limit {
                    return Err(Error::InvalidState("message exceeds size limit".into()));
                }
                if !whole {
                    waiting_since = Instant::now();
                } else if waiting_since.elapsed() >= timeout {
                    return Err(io::Error::from(io::ErrorKind::TimedOut).into());
                }
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) if super::is_timeout(&error) && waiting_since.elapsed() < timeout => {}
            Err(error) => return Err(error.into()),
        }
    }
}

impl Connection {
    /// Whether the system says that this process, or a program that it started,
    /// is on the other side.
    pub fn is_from_a_descendant(&self) -> bool {
        let own = std::process::id() as i32;
        let mut process = peer_process(&self.stream);
        // A chain of parents is short. The limit is for one that changes meanwhile.
        for _ in 0..256 {
            match process {
                Some(id) if id == own => return true,
                Some(id) if id > 1 => process = parent_of(id),
                _ => return false,
            }
        }
        false
    }

    /// Keep something for as long as this connection is open.
    pub fn keep(&mut self, value: Box<dyn Send>) {
        self.kept = Some(value);
    }

    /// Whether the other side has closed its end entirely. A client that only
    /// finished its request still listens. Sending nothing tells them apart.
    pub fn is_gone(&self) -> bool {
        // SAFETY: the descriptor is open as long as `self`, and no byte is read
        // from the pointer.
        let sent = unsafe {
            libc::send(
                self.stream.as_raw_fd(),
                [].as_ptr(),
                0,
                libc::MSG_DONTWAIT | NO_SIGNAL,
            )
        };
        sent < 0
            && matches!(
                io::Error::last_os_error().raw_os_error(),
                Some(libc::EPIPE | libc::ENOTCONN | libc::ECONNRESET)
            )
    }

    pub fn send(&mut self, data: &[u8]) -> Result<()> {
        self.stream.write_all(data)?;
        Ok(())
    }

    pub fn recv(&mut self, limit: usize) -> Result<Vec<u8>> {
        read_message(&mut self.stream, limit, self.read_timeout, self.accepted)
    }

    /// Set this connection's read budget. A client raises it only for a
    /// command the daemon answers after a profile worker finishes; local
    /// commands keep `ANSWER_TIMEOUT`.
    pub fn set_read_timeout(&mut self, timeout: Duration) -> Result<()> {
        unless_closed(self.stream.set_read_timeout(Some(timeout.min(READ_SLICE))))?;
        self.read_timeout = timeout;
        Ok(())
    }

    pub fn finish_send(&mut self) -> Result<()> {
        self.stream.shutdown(Shutdown::Write)?;
        Ok(())
    }

    /// Unix stream shutdown already marks the request complete; the response
    /// is delivered by closing the stream after the write.
    pub fn acknowledge(&mut self) -> Result<()> {
        Ok(())
    }

    pub fn flush(&mut self) -> Result<()> {
        Ok(())
    }
}

/// How long to wait for a free file before the next try to accept.
const NO_FILES_WAIT: Duration = Duration::from_millis(50);

/// Check who is there and bound every read and write.
fn prepare(stream: &UnixStream, owner: u32) -> Result<()> {
    verify_peer(stream, owner)?;
    stream.set_read_timeout(Some(READ_SLICE))?;
    stream.set_write_timeout(Some(IO_TIMEOUT))?;
    Ok(())
}

/// macOS refuses to set a timeout once the other side has closed. What it sent
/// before can still be read, and nothing waits for more.
fn unless_closed(set: io::Result<()>) -> io::Result<()> {
    match set {
        Err(error) if cfg!(target_os = "macos") && error.raw_os_error() == Some(libc::EINVAL) => {
            Ok(())
        }
        set => set,
    }
}

/// Wakes a blocked `Listener::accept` without needing the socket file on disk.
pub struct Waker {
    write: OwnedFd,
}

impl Waker {
    pub fn wake(self) {
        let byte = [1u8];
        // SAFETY: `self.write` is a live non-blocking pipe descriptor.
        let _ = unsafe { libc::write(self.write.as_raw_fd(), byte.as_ptr().cast(), 1) };
    }
}

pub struct Listener {
    listener: StdListener,
    endpoint: PathBuf,
    fallback_dir: Option<PathBuf>,
    owner: u32,
    wake_read: Option<OwnedFd>,
}

impl Listener {
    /// Prepare a self-pipe so `AcceptLoop::stop` can wake `accept` even if the
    /// socket file or state directory was removed.
    pub fn waker(&mut self) -> Result<Waker> {
        let mut fds = [0 as libc::c_int; 2];
        // SAFETY: `fds` is a valid two-element buffer.
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error().into());
        }
        // SAFETY: `pipe` succeeded and returned two owned descriptors.
        let read = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        let write = unsafe { OwnedFd::from_raw_fd(fds[1]) };
        for fd in [read.as_raw_fd(), write.as_raw_fd()] {
            // SAFETY: `fd` is a live pipe descriptor owned above.
            if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
                return Err(io::Error::last_os_error().into());
            }
            let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
            if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0
            {
                return Err(io::Error::last_os_error().into());
            }
        }
        self.listener.set_nonblocking(true)?;
        self.wake_read = Some(read);
        Ok(Waker { write })
    }

    pub fn accept(&mut self) -> Result<Connection> {
        if let Some(wake) = &self.wake_read {
            let mut fds = [
                libc::pollfd {
                    fd: self.listener.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: wake.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            loop {
                // SAFETY: both descriptors are owned by `self` and stay live for the call.
                let ready = unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) };
                if ready < 0 {
                    let error = io::Error::last_os_error();
                    if error.kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    return Err(error.into());
                }
                if fds[1].revents != 0 {
                    return Err(Error::Disconnected);
                }
                if fds[0].revents != 0 {
                    break;
                }
            }
        }
        let stream = match self.listener.accept() {
            Ok((stream, _)) => stream,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::ConnectionAborted
                ) =>
            {
                return Err(Error::Disconnected);
            }
            // The client waits in the queue until something is closed again.
            Err(error)
                if matches!(
                    error.raw_os_error(),
                    Some(libc::EMFILE | libc::ENFILE | libc::ENOBUFS | libc::ENOMEM)
                ) =>
            {
                std::thread::sleep(NO_FILES_WAIT);
                return Err(Error::Disconnected);
            }
            Err(error) => return Err(error.into()),
        };
        // macOS lets an accepted socket inherit `O_NONBLOCK` from a non-blocking
        // listener, so return it to blocking mode before setting read timeouts.
        if self.wake_read.is_some() {
            unless_closed(stream.set_nonblocking(false)).map_err(|_| Error::Disconnected)?;
        }
        // From here on a failure is about this client only. macOS refuses to set
        // a timeout, for example, once the other side is gone.
        prepare(&stream, self.owner).map_err(|error| match error {
            Error::PeerRejected => Error::PeerRejected,
            _ => Error::Disconnected,
        })?;
        Ok(Connection {
            stream,
            read_timeout: IO_TIMEOUT,
            accepted: true,
            kept: None,
        })
    }

    /// Where it listens, to remove it from another thread.
    pub fn endpoint(&self) -> PathBuf {
        self.endpoint.clone()
    }

    pub fn close(self) {
        let _ = remove_endpoint(&self.endpoint);
        if let Some(dir) = self.fallback_dir {
            let _ = std::fs::remove_dir(&dir);
        }
    }
}

pub fn bind(state: &Path) -> Result<Listener> {
    let owner = state_owner(state)?;
    let (endpoint, fallback_dir) = endpoint_path(state, true)?;
    remove_endpoint(&endpoint)?;
    let listener = StdListener::bind(&endpoint)?;
    std::fs::set_permissions(&endpoint, std::fs::Permissions::from_mode(0o600))?;
    Ok(Listener {
        listener,
        endpoint,
        fallback_dir,
        owner,
        wake_read: None,
    })
}

pub fn connect(state: &Path) -> Result<Connection> {
    connect_to(&endpoint_path(state, false)?.0)
}

fn connect_to(endpoint: &Path) -> Result<Connection> {
    let stream = match UnixStream::connect(endpoint) {
        Ok(stream) => stream,
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            ) =>
        {
            return Err(Error::Unavailable);
        }
        Err(error) => return Err(error.into()),
    };
    connected(stream)
}

/// The other side may have answered and closed already.
fn connected(stream: UnixStream) -> Result<Connection> {
    verify_peer(&stream, process_owner())?;
    unless_closed(stream.set_read_timeout(Some(READ_SLICE)))?;
    unless_closed(stream.set_write_timeout(Some(IO_TIMEOUT)))?;
    Ok(Connection {
        stream,
        read_timeout: IO_TIMEOUT,
        accepted: false,
        kept: None,
    })
}

/// The socket of one running `postquay run` or `session launch`, beside the one
/// of the service.
fn run_path(state: &Path, process: u32) -> Result<PathBuf> {
    let (service, _) = endpoint_path(state, false)?;
    Ok(service.with_file_name(format!("r{process}")))
}

/// Listen for the commands of the program that this process is about to start.
pub fn bind_run(state: &Path) -> Result<Listener> {
    let owner = state_owner(state)?;
    let endpoint = run_path(state, std::process::id())?;
    if let Some(dir) = endpoint.parent() {
        remove_ended_runs(dir);
    }
    remove_endpoint(&endpoint)?;
    let listener = StdListener::bind(&endpoint)?;
    std::fs::set_permissions(&endpoint, std::fs::Permissions::from_mode(0o600))?;
    Ok(Listener {
        listener,
        endpoint,
        fallback_dir: None,
        owner,
        wake_read: None,
    })
}

/// A launcher that was killed leaves its socket behind.
fn remove_ended_runs(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let process = name
            .to_str()
            .and_then(|name| name.strip_prefix('r'))
            .and_then(|number| number.parse::<i32>().ok())
            .filter(|process| *process > 0);
        // SAFETY: signal 0 only asks whether the process exists.
        if process.is_some_and(|process| unsafe { libc::kill(process, 0) } != 0)
            && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
        {
            let _ = remove_endpoint(&entry.path());
        }
    }
}

pub fn connect_run(state: &Path, process: u32) -> Result<Connection> {
    connect_to(&run_path(state, process)?)
}

pub fn ensure_state_dir(path: &Path, create: bool) -> Result<Option<PathBuf>> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() {
                return Err(Error::InvalidState("state directory is a symlink".into()));
            }
            if !metadata.is_dir() {
                return Err(Error::InvalidState("state path is not a directory".into()));
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            if !create {
                return Ok(None);
            }
            DirBuilder::new().recursive(true).mode(0o700).create(path)?;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
        }
        Err(error) => return Err(error.into()),
    }
    verify_private_dir(path)?;
    Ok(Some(path.to_path_buf()))
}

pub fn acquire_lock(state: &Path) -> Result<File> {
    let path = state.join(LOCK_FILE);
    refuse_reparse(&path, "lock file")?;
    let mut options = OpenOptions::new();
    options
        .read(true)
        .write(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW);
    let file = options.open(&path)?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(std::fs::TryLockError::WouldBlock) => Err(Error::AlreadyRunning),
        Err(std::fs::TryLockError::Error(error)) => Err(error.into()),
    }
}

pub fn refuse_reparse(path: &Path, label: &str) -> Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            Err(Error::InvalidState(format!("{label} is a symlink")))
        }
        Ok(_) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

fn endpoint_path(state: &Path, create: bool) -> Result<(PathBuf, Option<PathBuf>)> {
    let candidate = state.join(SOCKET_FILE);
    if candidate.as_os_str().len() <= MAX_SOCKET_PATH {
        return Ok((candidate, None));
    }
    // Every candidate is tried in the same order on both sides, so a client
    // finds the folder the service could use.
    let mut refused = None;
    for dir in fallback_dirs(state) {
        let usable = if create {
            ensure_fallback_dir(&dir)
        } else {
            verify_fallback_dir_for_client(&dir)
        };
        match usable {
            Ok(()) => return Ok((dir.join("s"), Some(dir))),
            Err(error) if refused.is_none() || matches!(error, Error::Unavailable) => {
                refused = Some(error);
            }
            Err(_) => {}
        }
    }
    Err(refused.unwrap_or(Error::Unavailable))
}

/// Short folders for the endpoint. Anyone can take a name in `/tmp` in advance,
/// so the system's own private folder for this user is the second choice. It is
/// not the first, because Linux removes it when the user's last login ends.
fn fallback_dirs(state: &Path) -> Vec<PathBuf> {
    let shared = fallback_dir(state);
    let name = shared.file_name().map(PathBuf::from).unwrap_or_default();
    let private = private_runtime_dir()
        .map(|dir| dir.join(name))
        .filter(|dir| dir.as_os_str().len() + 2 <= MAX_SOCKET_PATH);
    std::iter::once(shared).chain(private).collect()
}

/// Not read from the environment: a service started at login and a command in a
/// terminal must find the same folder.
fn private_runtime_dir() -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    let dir = {
        use std::os::unix::ffi::OsStringExt;
        let mut buffer = vec![0u8; libc::PATH_MAX as usize];
        // SAFETY: the buffer is writable for the length that is passed.
        let length = unsafe {
            libc::confstr(
                libc::_CS_DARWIN_USER_TEMP_DIR,
                buffer.as_mut_ptr().cast(),
                buffer.len(),
            )
        };
        if length < 2 || length > buffer.len() {
            return None;
        }
        buffer.truncate(length - 1);
        PathBuf::from(std::ffi::OsString::from_vec(buffer))
    };
    #[cfg(not(target_os = "macos"))]
    let dir = PathBuf::from(format!("/run/user/{}", process_owner()));
    verify_private_dir(&dir).ok().map(|()| dir)
}

fn fallback_dir(state: &Path) -> PathBuf {
    let uid = process_owner();
    let hash = format!("{:x}", Sha256::digest(state.as_os_str().as_bytes()));
    PathBuf::from("/tmp").join(format!("pq-{uid}-{}", &hash[..16]))
}

fn ensure_fallback_dir(dir: &Path) -> Result<()> {
    match std::fs::symlink_metadata(dir) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() || !metadata.is_dir() {
                return Err(Error::InvalidState(
                    "fallback endpoint directory is not a real directory".into(),
                ));
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            DirBuilder::new().mode(0o700).create(dir)?;
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
        }
        Err(error) => return Err(error.into()),
    }
    verify_private_dir(dir)
}

/// A client must never create the short fallback directory. If it is missing,
/// the service is offline; if it is present it must still be owner-only and
/// must not be a symlink.
fn verify_fallback_dir_for_client(dir: &Path) -> Result<()> {
    match std::fs::symlink_metadata(dir) {
        Ok(_) => verify_private_dir(dir),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Err(Error::Unavailable),
        Err(error) => Err(error.into()),
    }
}

fn remove_endpoint(path: &Path) -> Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) => {
            if !metadata.file_type().is_socket() {
                return Err(Error::InvalidState("endpoint path is not a socket".into()));
            }
            std::fs::remove_file(path)?;
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

fn verify_private_dir(path: &Path) -> Result<()> {
    let metadata = std::fs::symlink_metadata(path)?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(Error::InvalidState(
            "state directory must be a real directory".into(),
        ));
    }
    if metadata.uid() != process_owner() {
        return Err(Error::InvalidState(
            "state directory must be owned by the current user".into(),
        ));
    }
    let mode = metadata.permissions().mode();
    if mode & 0o077 != 0 || mode & 0o700 != 0o700 {
        return Err(Error::InvalidState(
            "state directory must be owner-only".into(),
        ));
    }
    Ok(())
}

fn state_owner(state: &Path) -> Result<u32> {
    let metadata = std::fs::symlink_metadata(state)?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(Error::InvalidState(
            "state directory must be a real directory".into(),
        ));
    }
    Ok(metadata.uid())
}

fn process_owner() -> u32 {
    unsafe { libc::geteuid() }
}

/// Verify the kernel-reported peer owner before any request or response is
/// exchanged.
///
/// The service passes the owner of its private state directory; a client
/// passes its own process owner. There is no bypass or configuration override.
pub(crate) fn verify_peer(stream: &UnixStream, expected_owner: u32) -> Result<()> {
    if peer_uid(stream)? != expected_owner {
        return Err(Error::PeerRejected);
    }
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn peer_uid(stream: &UnixStream) -> io::Result<u32> {
    let mut credentials: libc::ucred = unsafe { std::mem::zeroed() };
    let mut length = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    let result = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            &mut credentials as *mut _ as *mut libc::c_void,
            &mut length,
        )
    };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(credentials.uid)
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn peer_process(stream: &UnixStream) -> Option<i32> {
    let mut credentials: libc::ucred = unsafe { std::mem::zeroed() };
    let mut length = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: the pointers and the length describe `credentials`.
    let result = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            &mut credentials as *mut _ as *mut libc::c_void,
            &mut length,
        )
    };
    (result == 0).then_some(credentials.pid)
}

#[cfg(target_os = "macos")]
fn peer_process(stream: &UnixStream) -> Option<i32> {
    let mut process: libc::pid_t = 0;
    let mut length = std::mem::size_of::<libc::pid_t>() as libc::socklen_t;
    // SAFETY: the pointers and the length describe `process`.
    let result = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_LOCAL,
            libc::LOCAL_PEERPID,
            &mut process as *mut _ as *mut libc::c_void,
            &mut length,
        )
    };
    (result == 0).then_some(process)
}

#[cfg(not(any(target_os = "linux", target_os = "android", target_os = "macos")))]
fn peer_process(_stream: &UnixStream) -> Option<i32> {
    None
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn parent_of(process: i32) -> Option<i32> {
    let stat = std::fs::read(format!("/proc/{process}/stat")).ok()?;
    // The name comes in brackets and may hold any character, brackets too.
    let after = stat.iter().rposition(|byte| *byte == b')')? + 1;
    let text = std::str::from_utf8(&stat[after..]).ok()?;
    text.split_whitespace().nth(1)?.parse().ok()
}

#[cfg(target_os = "macos")]
fn parent_of(process: i32) -> Option<i32> {
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    // SAFETY: the pointer and the size describe `info`.
    let read = unsafe {
        libc::proc_pidinfo(
            process,
            libc::PROC_PIDTBSDINFO,
            0,
            &mut info as *mut _ as *mut libc::c_void,
            size,
        )
    };
    (read == size).then_some(info.pbi_ppid as i32)
}

#[cfg(not(any(target_os = "linux", target_os = "android", target_os = "macos")))]
fn parent_of(_process: i32) -> Option<i32> {
    None
}

#[cfg(target_os = "macos")]
fn peer_uid(stream: &UnixStream) -> io::Result<u32> {
    let mut uid: libc::uid_t = 0;
    let mut gid: libc::gid_t = 0;
    let result = unsafe { libc::getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(uid)
}

#[cfg(not(any(target_os = "linux", target_os = "android", target_os = "macos")))]
fn peer_uid(_stream: &UnixStream) -> io::Result<u32> {
    Err(io::Error::new(
        io::ErrorKind::PermissionDenied,
        "peer credentials are unavailable on this platform",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_client_that_left_is_told_from_one_that_still_listens() {
        let (server, client) = UnixStream::pair().expect("pair");
        let server = Connection {
            stream: server,
            read_timeout: IO_TIMEOUT,
            accepted: true,
            kept: None,
        };
        assert!(!server.is_gone());
        client.shutdown(Shutdown::Write).expect("request sent");
        assert!(!server.is_gone(), "it waits for the answer");
        drop(client);
        assert!(server.is_gone());
    }

    #[test]
    fn the_parents_of_a_process_lead_to_the_one_that_started_it() {
        let own = std::process::id() as i32;
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .expect("child");
        let parent = parent_of(child.id() as i32);
        let _ = child.kill();
        let _ = child.wait();
        assert_eq!(parent, Some(own));
        let (one, _other) = UnixStream::pair().expect("pair");
        assert_eq!(peer_process(&one), Some(own));
    }

    #[test]
    fn reads_the_kernel_reported_peer_owner_on_a_real_connection() {
        let dir = PrivateDir::new("peer");
        let endpoint = dir.path().join("socket");
        let listener = StdListener::bind(&endpoint).unwrap();
        let client = UnixStream::connect(&endpoint).unwrap();
        let (server, _) = listener.accept().unwrap();
        assert_eq!(peer_uid(&server).unwrap(), process_owner());
        assert_eq!(peer_uid(&client).unwrap(), process_owner());
    }

    #[test]
    fn a_client_that_is_gone_does_not_end_the_listener() {
        let dir = PrivateDir::new("gone");
        let endpoint = dir.path().join("socket");
        let mut listener = Listener {
            listener: StdListener::bind(&endpoint).unwrap(),
            endpoint: endpoint.clone(),
            fallback_dir: None,
            owner: process_owner(),
            wake_read: None,
        };
        drop(UnixStream::connect(&endpoint).unwrap());
        assert!(matches!(
            listener.accept(),
            Ok(_) | Err(Error::Disconnected)
        ));
        let _client = UnixStream::connect(&endpoint).unwrap();
        assert!(listener.accept().is_ok());
    }

    #[test]
    fn rejects_a_real_peer_with_a_different_expected_owner_and_serves_a_matching_peer() {
        let dir = PrivateDir::new("denied");
        let endpoint = dir.path().join("socket");
        let listener = StdListener::bind(&endpoint).unwrap();

        let mut rejected = UnixStream::connect(&endpoint).unwrap();
        let (server, _) = listener.accept().unwrap();
        let actual = peer_uid(&server).unwrap();
        assert_eq!(actual, process_owner());
        let different = actual.wrapping_add(1);
        assert_ne!(different, actual);
        assert!(matches!(
            verify_peer(&server, different),
            Err(Error::PeerRejected)
        ));

        // The request is queued but never read or answered by the rejected
        // server, so the client observes an empty response.
        let request = b"{\"version\":1,\"command\":\"status\"}";
        rejected.write_all(request).unwrap();
        rejected.shutdown(Shutdown::Write).unwrap();
        server.set_nonblocking(true).unwrap();
        let mut pending = [0u8; 64];
        let peeked = unsafe {
            libc::recv(
                server.as_raw_fd(),
                pending.as_mut_ptr() as *mut libc::c_void,
                pending.len(),
                libc::MSG_PEEK,
            )
        };
        assert_eq!(peeked, request.len() as isize);
        drop(server);
        let mut response = Vec::new();
        match rejected.read_to_end(&mut response) {
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::ConnectionReset => {}
            Err(error) => panic!("unexpected rejected connection result: {error}"),
        }
        assert!(response.is_empty());

        // A permitted connection with the actual owner is served.
        let mut permitted = UnixStream::connect(&endpoint).unwrap();
        let (mut server, _) = listener.accept().unwrap();
        verify_peer(&server, actual).unwrap();
        permitted.write_all(request).unwrap();
        permitted.shutdown(Shutdown::Write).unwrap();
        let mut received = Vec::new();
        server.read_to_end(&mut received).unwrap();
        assert_eq!(received, request);
        server.write_all(b"{\"ok\":true}").unwrap();
        server.shutdown(Shutdown::Write).unwrap();
        let mut response = Vec::new();
        permitted.read_to_end(&mut response).unwrap();
        assert_eq!(response, b"{\"ok\":true}");
    }

    #[test]
    fn binds_and_connects_with_the_actual_directory_and_process_owner() {
        let dir = PrivateDir::new("bind");
        let mut listener = bind(dir.path()).unwrap();
        let handle = std::thread::spawn(move || {
            let mut connection = listener.accept().unwrap();
            let request = connection.recv(crate::ipc::REQUEST_LIMIT).unwrap();
            connection.send(b"response").unwrap();
            connection.flush().unwrap();
            listener.close();
            request
        });

        let mut client = connect(dir.path()).unwrap();
        client.send(b"request").unwrap();
        client.finish_send().unwrap();
        let response = client.recv(crate::ipc::RESPONSE_LIMIT).unwrap();
        assert_eq!(response, b"response");
        assert_eq!(handle.join().unwrap(), b"request");
    }

    /// A reader that gives up waiting before each scripted step.
    struct GivesUpWaiting(Vec<Vec<u8>>, bool);

    impl Read for GivesUpWaiting {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            self.1 = !self.1;
            if self.1 {
                return Err(io::ErrorKind::WouldBlock.into());
            }
            let Some(part) = (!self.0.is_empty()).then(|| self.0.remove(0)) else {
                return Ok(0);
            };
            buffer[..part.len()].copy_from_slice(&part);
            Ok(part.len())
        }
    }

    #[test]
    fn a_missed_wake_up_does_not_lose_a_complete_message() {
        let parts = || GivesUpWaiting(vec![b"one ".to_vec(), b"two".to_vec()], false);
        let message = read_message(&mut parts(), 7, Duration::from_secs(5), false).unwrap();
        assert_eq!(message, b"one two");
        assert!(matches!(
            read_message(&mut parts(), 6, Duration::from_secs(5), false),
            Err(Error::InvalidState(_))
        ));
        // Once the time is up, it is still reported as a timeout.
        assert!(matches!(
            read_message(&mut parts(), 7, Duration::ZERO, false),
            Err(Error::Io(error)) if super::super::is_timeout(&error)
        ));
    }

    /// A launcher answers a command and closes, often before the command goes on.
    #[test]
    fn an_answer_is_read_after_the_other_side_closed() {
        let dir = PrivateDir::new("closed");
        let endpoint = dir.path().join("socket");
        let listener = StdListener::bind(&endpoint).unwrap();
        for answer in ["synthetic", ""] {
            let stream = UnixStream::connect(&endpoint).unwrap();
            let (mut launcher, _) = listener.accept().unwrap();
            launcher.write_all(answer.as_bytes()).unwrap();
            drop(launcher);
            let mut connection = connected(stream).unwrap();
            connection
                .set_read_timeout(super::super::ANSWER_TIMEOUT)
                .unwrap();
            assert_eq!(connection.recv(64).unwrap(), answer.as_bytes());
        }
    }

    #[test]
    fn applies_a_per_connection_read_timeout() {
        let dir = PrivateDir::new("timeout");
        let endpoint = dir.path().join("socket");
        let listener = StdListener::bind(&endpoint).unwrap();
        let peer = UnixStream::connect(&endpoint).unwrap();
        let (server, _) = listener.accept().unwrap();
        let mut connection = Connection {
            stream: server,
            read_timeout: IO_TIMEOUT,
            accepted: false,
            kept: None,
        };
        connection
            .set_read_timeout(std::time::Duration::from_millis(50))
            .unwrap();
        let started = std::time::Instant::now();
        let error = connection.recv(64).unwrap_err();
        assert!(
            matches!(error, Error::Io(ref error) if crate::ipc::is_timeout(error)),
            "unexpected error: {error}"
        );
        assert!(
            started.elapsed() < IO_TIMEOUT,
            "the per-connection timeout was not applied: {:?}",
            started.elapsed()
        );
        drop(peer);
    }

    #[test]
    fn a_taken_name_in_tmp_does_not_keep_the_service_from_starting() {
        let state = PathBuf::from("/").join("deep".repeat(40)).join(format!(
            "taken-{}-{}",
            std::process::id(),
            std::time::UNIX_EPOCH.elapsed().unwrap().as_nanos()
        ));
        let taken = fallback_dir(&state);
        // Anything that is not our own private folder stands for another user's.
        std::fs::write(&taken, b"").unwrap();
        let service = endpoint_path(&state, true);
        let client = endpoint_path(&state, false);
        std::fs::remove_file(&taken).unwrap();
        if private_runtime_dir().is_none() {
            assert!(service.is_err(), "there is no second choice here");
            return;
        }
        let (endpoint, dir) = service.unwrap();
        let dir = dir.unwrap();
        assert_ne!(dir, taken);
        assert_eq!(client.unwrap().0, endpoint, "both sides agree");
        std::fs::remove_dir(&dir).unwrap();
        assert!(matches!(
            endpoint_path(&state, false),
            Err(Error::Unavailable)
        ));
    }

    #[test]
    fn a_request_sent_byte_by_byte_cannot_hold_up_the_service() {
        struct Drip;
        impl Read for Drip {
            fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
                std::thread::sleep(Duration::from_millis(5));
                buffer[0] = b'x';
                Ok(1)
            }
        }
        let started = Instant::now();
        let error = read_message(&mut Drip, 1_000_000, Duration::from_millis(60), true);
        assert!(error.is_err());
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn refuses_a_missing_client_fallback_directory() {
        let dir = unique_fallback_dir("missing");
        assert!(!dir.exists());
        assert!(matches!(
            verify_fallback_dir_for_client(&dir),
            Err(Error::Unavailable)
        ));
    }

    #[test]
    fn refuses_a_nonprivate_client_fallback_directory() {
        let dir = unique_fallback_dir("private");
        assert!(!dir.exists());
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(verify_fallback_dir_for_client(&dir).is_ok());

        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(matches!(
            verify_fallback_dir_for_client(&dir),
            Err(Error::InvalidState(_))
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn refuses_a_symlink_client_fallback_directory() {
        let dir = unique_fallback_dir("link");
        let target = unique_fallback_dir("target");
        assert!(!dir.exists());
        assert!(!target.exists());
        std::fs::create_dir(&target).unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::os::unix::fs::symlink(&target, &dir).unwrap();
        assert!(matches!(
            verify_fallback_dir_for_client(&dir),
            Err(Error::InvalidState(_))
        ));
        let _ = std::fs::remove_file(&dir);
        let _ = std::fs::remove_dir_all(&target);
    }

    fn unique_fallback_dir(label: &str) -> PathBuf {
        let state = std::env::temp_dir().join(format!("pq-{label}-{}", uuid::Uuid::new_v4()));
        fallback_dir(&state)
    }

    struct PrivateDir {
        path: PathBuf,
    }

    impl PrivateDir {
        fn new(label: &str) -> Self {
            // The macOS per-user temporary directory is too long for a socket.
            let path =
                PathBuf::from("/tmp").join(format!("pq-peer-{label}-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir(&path).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for PrivateDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }
}

//! Operator-approved local CLI sessions.
//!
//! A session pins one binding, channel generation, agent, instance, allowed
//! actions and expiry. The service stores only a SHA-256 digest of the
//! capability. Linux launchers pass the capability to a child through a sealed
//! memfd on file descriptor 3; macOS launchers use an unlinked, read-only POSIX
//! shared-memory object on the same descriptor. The capability never appears in
//! argv, environment, logs, files or snapshots. Sessions live in service memory
//! and fail closed on restart or revoke.

use crate::bindings::Context;
use crate::domain::ErrorBody;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fmt;
use std::io;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use uuid::Uuid;

#[cfg(unix)]
pub(crate) const WAKE_PROCESS_GROUP: &str = "POSTQUAY_WAKE_PROCESS_GROUP";

pub const DEFAULT_TTL_SECONDS: u64 = 8 * 60 * 60;
pub const MIN_TTL_SECONDS: u64 = 1;
pub const MAX_TTL_SECONDS: u64 = 24 * 60 * 60;
pub const MAX_SESSIONS: usize = 256;
pub const ACTIONS: &[&str] = &[
    "context",
    "inbox",
    "thread",
    "receipt",
    "send",
    "reply",
    "resolve",
    "attachment",
    "claim",
    "renew",
    "release",
    "effect_record",
    "effect_resolve",
    "coordination",
    "transition",
    "coordination_grant",
    "coordination_policy",
    "wait",
    "memory_read",
    "memory_write",
    "review_read",
    "review_write",
];

const REVOKED_GRACE_SECONDS: u64 = 60;
#[cfg(any(target_os = "linux", target_os = "macos"))]
const HANDLE_PREFIX: &str = "postquay-session-v1:";
#[cfg(any(target_os = "linux", target_os = "macos"))]
const HANDLE_FD: i32 = 3;
/// Fixed size of the macOS shared-memory handle. The capability line is
/// written at offset 0 and the rest stays zero, so a reader can map the whole
/// object and reject an unrelated regular file of another size.
#[cfg(target_os = "macos")]
const HANDLE_BYTES: usize = 4096;

/// Verified send-time identity captured when a session is approved. Local
/// channels use the fixed labels `local`/`local`/`unknown` plus a deterministic
/// local device ID, so the OS user and host name are never read or recorded.
/// Remote profiles use their enrolled account and device (labels stay `unknown`
/// until the server roster is fetched). The values never come from a request
/// payload.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Identity {
    pub account_id: String,
    pub username: String,
    pub hostname: String,
    pub device_id: String,
}

impl Identity {
    /// The honest local identity for a local-only channel: no environment
    /// reads, no OS user name and no host name.
    pub fn local(state_dir: &std::path::Path) -> Self {
        Self {
            account_id: "local".to_owned(),
            username: "local".to_owned(),
            hostname: "unknown".to_owned(),
            device_id: local_device_id(state_dir),
        }
    }

    /// A remote profile's enrolled identity; display labels are not fetched in
    /// F-064, so they read `unknown` rather than being inferred.
    pub fn remote(account_id: Option<&str>, device_id: Option<&str>) -> Self {
        Self {
            account_id: account_id.unwrap_or("unknown").to_owned(),
            username: "unknown".to_owned(),
            hostname: "unknown".to_owned(),
            device_id: device_id.unwrap_or("unknown").to_owned(),
        }
    }
}

/// One deterministic UUID-shaped local device ID from the state directory.
pub fn local_device_id(state_dir: &std::path::Path) -> String {
    let canonical = state_dir
        .canonicalize()
        .unwrap_or_else(|_| state_dir.to_path_buf());
    let digest = Sha256::digest(canonical.to_string_lossy().as_bytes());
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Uuid::from_bytes(bytes).to_string()
}

#[derive(Clone, Debug)]
pub struct Grant {
    pub session_id: String,
    pub instance_id: String,
    pub binding_id: String,
    pub channel_id: String,
    pub channel: String,
    pub generation: i64,
    pub agent_id: String,
    pub agent: String,
    pub account_id: String,
    pub username: String,
    pub hostname: String,
    pub device_id: String,
    pub root: String,
    pub fleet: Option<crate::fleet_binding::FleetBinding>,
    pub actions: Vec<String>,
    pub expires_at: Instant,
    /// When the session was approved, in Unix milliseconds. F-051 compares it
    /// with `wake_requested_at` so a session that was already running before a
    /// wake can never mark or verify that wake.
    pub issued_at_millis: u64,
    pub expires_at_epoch: u64,
    pub revoked_at: Option<Instant>,
}

impl Grant {
    pub fn expires_in_seconds(&self) -> u64 {
        self.expires_at
            .saturating_duration_since(Instant::now())
            .as_secs()
    }

    pub fn revoked(&self) -> bool {
        self.revoked_at.is_some()
    }

    pub fn allows(&self, action: &str) -> bool {
        self.actions.iter().any(|allowed| allowed == action)
    }
}

#[derive(Default)]
pub struct Sessions {
    grants: HashMap<String, Grant>,
    by_id: HashMap<String, String>,
    capture: HashMap<String, crate::task_capture::Capture>,
    startup_briefs: HashMap<String, crate::startup_brief::Startup>,
}

impl Sessions {
    pub fn create(
        &mut self,
        context: &Context,
        identity: &Identity,
        ttl_seconds: u64,
    ) -> Result<(Grant, String), ErrorBody> {
        if !(MIN_TTL_SECONDS..=MAX_TTL_SECONDS).contains(&ttl_seconds) {
            return Err(invalid_ttl());
        }
        self.prune();
        if self.grants.len() >= MAX_SESSIONS {
            // An ended session is kept a while only to explain itself. It must
            // not use up a place, or many short commands lock the agent out.
            let ended = self
                .grants
                .values()
                .filter_map(|grant| Some((grant.revoked_at?, grant.session_id.clone())))
                .min();
            match ended {
                Some((_, session_id)) => self.remove(&session_id),
                None => return Err(session_limit()),
            }
        }

        let session_id = Uuid::new_v4().to_string();
        let instance_id = Uuid::new_v4().to_string();
        let capability = new_capability();
        let hash = capability_hash(&capability);
        let issued_at_millis = epoch_millis();
        let issued_at_epoch = issued_at_millis / 1000;
        let grant = Grant {
            session_id: session_id.clone(),
            instance_id,
            binding_id: context.binding.clone(),
            channel_id: context.channel_id.clone(),
            channel: context.channel.clone(),
            generation: context.generation,
            agent_id: context.agent_id.clone(),
            agent: context.agent.clone(),
            account_id: identity.account_id.clone(),
            username: identity.username.clone(),
            hostname: identity.hostname.clone(),
            device_id: identity.device_id.clone(),
            root: context.root.clone(),
            fleet: crate::fleet_binding::FleetBinding::from_context(context)?,
            actions: ACTIONS.iter().map(|action| (*action).to_owned()).collect(),
            expires_at: Instant::now() + Duration::from_secs(ttl_seconds),
            issued_at_millis,
            expires_at_epoch: issued_at_epoch + ttl_seconds,
            revoked_at: None,
        };
        self.by_id.insert(session_id, hash.clone());
        self.grants.insert(hash, grant.clone());
        Ok((grant, capability))
    }

    pub fn authorize(&mut self, capability: &str) -> Result<Grant, ErrorBody> {
        if !valid_capability(capability) {
            return Err(session_invalid());
        }
        let hash = capability_hash(capability);
        if let Some(grant) = self.grants.get(&hash) {
            if grant.revoked() {
                return Err(session_revoked());
            }
            if Instant::now() >= grant.expires_at {
                let session_id = grant.session_id.clone();
                self.remove(&session_id);
                self.prune();
                return Err(session_expired());
            }
        } else {
            self.prune();
            return Err(session_invalid());
        }
        self.prune();
        self.grants.get(&hash).cloned().ok_or_else(session_invalid)
    }

    pub(crate) fn configure_startup_brief(
        &mut self,
        session_id: &str,
        brief: crate::startup_brief::Settings,
    ) {
        self.startup_briefs.insert(
            session_id.to_owned(),
            crate::startup_brief::Startup::new(brief),
        );
    }

    pub(crate) fn startup_brief(
        &mut self,
        session_id: &str,
        callback: crate::startup_brief::Callback,
    ) -> serde_json::Value {
        self.startup_briefs
            .get_mut(session_id)
            .map_or_else(|| serde_json::json!({}), |state| state.callback(callback))
    }

    pub(crate) fn enable_capture(&mut self, session_id: &str, task_id: String) {
        self.capture.insert(
            session_id.to_owned(),
            crate::task_capture::Capture::new(task_id),
        );
    }

    pub(crate) fn capture(
        &mut self,
        session_id: &str,
    ) -> Option<&mut crate::task_capture::Capture> {
        self.capture.get_mut(session_id)
    }

    pub(crate) fn has_pending_capture(&mut self, channel: &str, task: &str) -> bool {
        self.prune();
        self.capture.iter().any(|(session, capture)| {
            capture.has_pending_for(task)
                && self
                    .by_id
                    .get(session)
                    .and_then(|key| self.grants.get(key))
                    .is_some_and(|grant| grant.channel_id == channel)
        })
    }

    pub(crate) fn pause_capture(&mut self, session_id: &str) -> Result<bool, ErrorBody> {
        self.check(session_id)?;
        Ok(self.capture.remove(session_id).is_some())
    }

    pub fn revoke(&mut self, session_id: &str) -> Result<bool, ErrorBody> {
        self.prune();
        let Some(hash) = self.by_id.get(session_id).cloned() else {
            return Err(unknown_session());
        };
        let Some(grant) = self.grants.get_mut(&hash) else {
            return Err(unknown_session());
        };
        if grant.revoked() {
            return Ok(false);
        }
        grant.revoked_at = Some(Instant::now());
        self.capture.remove(session_id);
        self.startup_briefs.remove(session_id);
        Ok(true)
    }

    /// The binding behind one live session ID. Used to cancel that binding's
    /// pending wakes on revoke without keeping the capability (F-051).
    pub fn binding_for(&self, session_id: &str) -> Option<String> {
        let hash = self.by_id.get(session_id)?;
        self.grants.get(hash).map(|grant| grant.binding_id.clone())
    }

    /// Recheck one live session by ID for a deferred command that captured its
    /// grant before a long copy. The service never keeps the capability, so the
    /// lookup is by session ID; the errors match `authorize`.
    pub fn check(&mut self, session_id: &str) -> Result<(), ErrorBody> {
        let Some(hash) = self.by_id.get(session_id).cloned() else {
            self.prune();
            return Err(session_invalid());
        };
        let Some(grant) = self.grants.get(&hash) else {
            self.prune();
            return Err(session_invalid());
        };
        if grant.revoked() {
            self.prune();
            return Err(session_revoked());
        }
        if Instant::now() >= grant.expires_at {
            self.remove(session_id);
            self.prune();
            return Err(session_expired());
        }
        self.prune();
        Ok(())
    }

    fn remove(&mut self, session_id: &str) {
        self.capture.remove(session_id);
        self.startup_briefs.remove(session_id);
        if let Some(hash) = self.by_id.remove(session_id) {
            self.grants.remove(&hash);
        }
    }

    fn prune(&mut self) {
        let now = Instant::now();
        let expired: Vec<(String, String)> = self
            .grants
            .iter()
            .filter(|(_, grant)| {
                let expired = now >= grant.expires_at;
                let revoked_long_enough = grant
                    .revoked_at
                    .is_some_and(|at| now.duration_since(at).as_secs() >= REVOKED_GRACE_SECONDS);
                expired || revoked_long_enough
            })
            .map(|(hash, grant)| (hash.clone(), grant.session_id.clone()))
            .collect();
        for (hash, session_id) in expired {
            self.grants.remove(&hash);
            self.by_id.remove(&session_id);
            self.capture.remove(&session_id);
            self.startup_briefs.remove(&session_id);
        }
    }

    /// The channel behind one live capability. Used by F-054's capability
    /// refusal before an agent command reaches a legacy attachment; an unknown,
    /// expired or revoked capability returns `None` and the normal authorization
    /// error is reported instead.
    pub fn channel_for(&self, capability: &str) -> Option<String> {
        self.grants
            .get(&capability_hash(capability))
            .map(|grant| grant.channel_id.clone())
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.grants.len()
    }

    /// The session ID behind one capability, used by deferred-command tests to
    /// revoke or expire the session mid-copy without keeping the capability.
    #[cfg(test)]
    pub fn session_id_for(&self, capability: &str) -> Option<String> {
        self.grants
            .get(&capability_hash(capability))
            .map(|grant| grant.session_id.clone())
    }
}

#[derive(Debug)]
pub enum HandleError {
    #[allow(dead_code)] // Constructed on unsupported platforms.
    Unsupported,
    Io(io::Error),
}

impl fmt::Display for HandleError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsupported => write!(formatter, "session handles are not supported yet"),
            Self::Io(error) => write!(formatter, "session handle error: {error}"),
        }
    }
}

impl std::error::Error for HandleError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::Unsupported => None,
        }
    }
}

impl From<io::Error> for HandleError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// The process that started this session, for programs that close what they
/// inherited. It names a place to ask and is no secret.
#[cfg(any(target_os = "linux", target_os = "macos"))]
const LAUNCHER: &str = "POSTQUAY_SESSION_PID";

/// The session that this process runs in, if there is one.
pub struct Inherited {
    /// Missing when a session is open, but not for this process.
    pub capability: Option<String>,
    /// The launcher did not say. It may do so when it is asked again.
    pub unanswered: bool,
}

/// Look for the session of an operator-approved launch: on the inherited
/// descriptor, or else at the launcher. Node.js and other programs hand only
/// their standard streams to what they start.
pub fn inherited() -> Option<&'static Inherited> {
    static FOUND: std::sync::OnceLock<Option<Inherited>> = std::sync::OnceLock::new();
    FOUND
        .get_or_init(|| match read_handle() {
            Some(capability) => Some(Inherited {
                capability: Some(capability),
                unanswered: false,
            }),
            None => ask_launcher(),
        })
        .as_ref()
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn ask_launcher() -> Option<Inherited> {
    let process = std::env::var(LAUNCHER).ok()?.parse().ok()?;
    let state = crate::service::state_dir().ok()?;
    let mut connection = match crate::ipc::connect_run(&state, process) {
        Ok(connection) => connection,
        // Nobody answers at this place any more: the session is over.
        Err(crate::ipc::Error::Unavailable) => return None,
        // A launcher that cannot be reached is still there.
        Err(_) => {
            return Some(Inherited {
                capability: None,
                unanswered: true,
            });
        }
    };
    // On a busy computer the launcher can take as long as the service.
    let answer = connection
        .set_read_timeout(crate::ipc::ANSWER_TIMEOUT)
        .and_then(|()| connection.recv(128));
    let unanswered = answer.is_err();
    let answer = answer.unwrap_or_default();
    let capability = std::str::from_utf8(&answer)
        .ok()
        .and_then(|text| text.trim().strip_prefix(HANDLE_PREFIX))
        .filter(|capability| valid_capability(capability))
        .map(str::to_owned);
    Some(Inherited {
        capability,
        unanswered,
    })
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn ask_launcher() -> Option<Inherited> {
    None
}

/// Tell the session to the commands of the launched program, and to nobody
/// else: the system says which process asks and who started it. Returns the
/// place to remove afterwards. Without it the descriptor still works.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn answer_commands(capability: &str) -> Option<std::path::PathBuf> {
    let state = crate::service::state_dir().ok()?;
    let mut listener = crate::ipc::bind_run(&state).ok()?;
    let endpoint = listener.endpoint();
    let answer = format!("{HANDLE_PREFIX}{capability}\n");
    let served = std::thread::Builder::new()
        .name("session".into())
        .spawn(move || {
            loop {
                match listener.accept() {
                    Ok(mut connection) if connection.is_from_a_descendant() => {
                        let _ = connection.send(answer.as_bytes());
                    }
                    Ok(_)
                    | Err(crate::ipc::Error::Disconnected | crate::ipc::Error::PeerRejected) => {}
                    Err(_) => return,
                }
            }
        });
    if served.is_err() {
        let _ = std::fs::remove_file(&endpoint);
        return None;
    }
    Some(endpoint)
}

/// Read the capability inherited from an operator-approved launch.
#[cfg(target_os = "linux")]
fn read_handle() -> Option<String> {
    let expected = libc::F_SEAL_WRITE | libc::F_SEAL_SHRINK | libc::F_SEAL_GROW | libc::F_SEAL_SEAL;
    let seals = unsafe { libc::fcntl(HANDLE_FD, libc::F_GET_SEALS) };
    if seals < 0 || seals & expected != expected {
        return None;
    }

    let mut buffer = [0u8; 128];
    let length = unsafe { libc::pread(HANDLE_FD, buffer.as_mut_ptr().cast(), buffer.len(), 0) };
    if length <= 0 {
        return None;
    }
    let text = std::str::from_utf8(&buffer[..length as usize]).ok()?;
    let capability = text.trim().strip_prefix(HANDLE_PREFIX)?;
    valid_capability(capability).then(|| capability.to_owned())
}

/// Read the capability from the unlinked shared-memory handle inherited on FD 3.
///
/// macOS has no `memfd_create`; the launcher creates a POSIX shared-memory
/// object, reopens it read-only, unlinks the name immediately and writes the
/// capability through `mmap` only after the unlink. The kernel reports a
/// shared-memory object with no file type bits and rounds its size up to a whole
/// page (16 KiB on Apple Silicon), and it refuses `read` and private mappings.
/// This reader therefore requires a read-only object with no file type and
/// exactly the rounded handle size, maps it shared and read-only from offset 0
/// and unmaps it. The same descriptor can serve any number of agent commands,
/// and a regular file, pipe, socket or writable descriptor is never treated as
/// a handle.
#[cfg(target_os = "macos")]
fn read_handle() -> Option<String> {
    read_handle_at(HANDLE_FD)
}

#[cfg(target_os = "macos")]
fn read_handle_at(fd: i32) -> Option<String> {
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd, &mut stat) } != 0 {
        return None;
    }
    let mode = stat.st_mode as u32;
    if mode & (libc::S_IFMT as u32) != 0 {
        return None;
    }
    let page = usize::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) })
        .ok()
        .filter(|page| *page > 0)?;
    if stat.st_size != HANDLE_BYTES.next_multiple_of(page) as libc::off_t {
        return None;
    }
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 || flags & libc::O_ACCMODE != libc::O_RDONLY {
        return None;
    }

    let mapped = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            HANDLE_BYTES,
            libc::PROT_READ,
            libc::MAP_SHARED,
            fd,
            0,
        )
    };
    if mapped == libc::MAP_FAILED {
        return None;
    }
    let bytes = unsafe { std::slice::from_raw_parts(mapped.cast::<u8>(), HANDLE_BYTES) };
    let end = bytes
        .iter()
        .position(|byte| *byte == b'\n' || *byte == 0)
        .unwrap_or(bytes.len());
    let capability = std::str::from_utf8(&bytes[..end])
        .ok()
        .and_then(|text| text.strip_prefix(HANDLE_PREFIX))
        .filter(|capability| valid_capability(capability))
        .map(str::to_owned);
    unsafe {
        libc::munmap(mapped, HANDLE_BYTES);
    }
    capability
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn read_handle() -> Option<String> {
    None
}

/// Spawn a program with the capability on an inherited sealed memfd.
#[cfg(target_os = "linux")]
fn spawn(
    program: &str,
    args: &[String],
    capability: &str,
    root: &str,
    group: &signals::ProcessGroup,
) -> Result<std::process::Child, HandleError> {
    use std::io::{Seek, SeekFrom, Write};
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::process::CommandExt;

    let content = format!("{HANDLE_PREFIX}{capability}\n");
    let fd = unsafe {
        libc::memfd_create(
            c"postquay-session".as_ptr(),
            libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING,
        )
    };
    if fd < 0 {
        return Err(HandleError::Io(io::Error::last_os_error()));
    }
    let mut handle = unsafe { std::fs::File::from_raw_fd(fd) };
    handle.write_all(content.as_bytes())?;
    handle.seek(SeekFrom::Start(0))?;
    let seals = libc::F_SEAL_WRITE | libc::F_SEAL_SHRINK | libc::F_SEAL_GROW | libc::F_SEAL_SEAL;
    if unsafe { libc::fcntl(fd, libc::F_ADD_SEALS, seals) } < 0 {
        return Err(HandleError::Io(io::Error::last_os_error()));
    }
    let raw = handle.as_raw_fd();

    let mut command = std::process::Command::new(program);
    command
        .args(args)
        .current_dir(root)
        .env(LAUNCHER, std::process::id().to_string());
    group.configure(&mut command);
    unsafe {
        command.pre_exec(move || {
            if raw == HANDLE_FD {
                if libc::fcntl(HANDLE_FD, libc::F_SETFD, 0) < 0 {
                    return Err(io::Error::last_os_error());
                }
            } else if libc::dup2(raw, HANDLE_FD) < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let child = command.spawn().map_err(HandleError::Io)?;
    drop(handle);
    Ok(child)
}

/// Create the macOS shared-memory handle: a random `O_EXCL` name, mode 0600,
/// a read-only descriptor and an immediate unlink. The capability is written
/// only after the name is gone, so even an abrupt crash cannot leave a named
/// object carrying it. On every error path the name is unlinked and the
/// descriptors are closed; if `shm_open` is unavailable the launch fails closed.
#[cfg(target_os = "macos")]
fn create_shared_handle(capability: &str) -> Result<std::os::fd::OwnedFd, HandleError> {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

    let content = format!("{HANDLE_PREFIX}{capability}\n");
    if content.len() >= HANDLE_BYTES {
        return Err(HandleError::Io(io::Error::new(
            io::ErrorKind::InvalidInput,
            "the session handle does not fit the shared-memory object",
        )));
    }

    // 96 random bits in a name short enough for the POSIX shared-memory name
    // limit; `O_EXCL` makes a collision fail closed instead of reusing another
    // object. The name never persists: it is unlinked before the spawn.
    let unique = Uuid::new_v4().simple().to_string();
    let name = format!("/pq{}", &unique[..24]);
    let cname = std::ffi::CString::new(name).map_err(|_| {
        HandleError::Io(io::Error::new(
            io::ErrorKind::InvalidInput,
            "the session handle name is invalid",
        ))
    })?;

    let rw = unsafe {
        libc::shm_open(
            cname.as_ptr(),
            libc::O_CREAT | libc::O_EXCL | libc::O_RDWR,
            0o600,
        )
    };
    if rw < 0 {
        return Err(HandleError::Io(io::Error::last_os_error()));
    }
    let rw = unsafe { OwnedFd::from_raw_fd(rw) };

    if unsafe { libc::ftruncate(rw.as_raw_fd(), HANDLE_BYTES as libc::off_t) } != 0 {
        let error = io::Error::last_os_error();
        unsafe { libc::shm_unlink(cname.as_ptr()) };
        return Err(HandleError::Io(error));
    }

    // Reopen read-only before unlinking; the read-only descriptor keeps the
    // object alive and sees the write below through the same memory object.
    let ro = unsafe { libc::shm_open(cname.as_ptr(), libc::O_RDONLY, 0) };
    if ro < 0 {
        let error = io::Error::last_os_error();
        let _ = unsafe { libc::ftruncate(rw.as_raw_fd(), 0) };
        unsafe { libc::shm_unlink(cname.as_ptr()) };
        return Err(HandleError::Io(error));
    }
    let ro = unsafe { OwnedFd::from_raw_fd(ro) };

    if unsafe { libc::shm_unlink(cname.as_ptr()) } != 0 {
        // Never leave a readable capability behind a named object. Zeroing the
        // object makes a failed launch harmless even when unlink fails.
        let error = io::Error::last_os_error();
        let _ = unsafe { libc::ftruncate(rw.as_raw_fd(), 0) };
        drop(ro);
        return Err(HandleError::Io(error));
    }

    // Write only after the name is gone, so a crash cannot leave a named object
    // carrying the capability.
    let mapped = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            HANDLE_BYTES,
            libc::PROT_WRITE,
            libc::MAP_SHARED,
            rw.as_raw_fd(),
            0,
        )
    };
    if mapped == libc::MAP_FAILED {
        return Err(HandleError::Io(io::Error::last_os_error()));
    }
    unsafe {
        std::ptr::copy_nonoverlapping(content.as_ptr(), mapped.cast::<u8>(), content.len());
    }
    if unsafe { libc::munmap(mapped, HANDLE_BYTES) } != 0 {
        return Err(HandleError::Io(io::Error::last_os_error()));
    }
    drop(rw);

    if unsafe { libc::fcntl(ro.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
        return Err(HandleError::Io(io::Error::last_os_error()));
    }
    Ok(ro)
}

/// Spawn a program with the capability on an unlinked shared-memory handle.
///
/// macOS has no `memfd_create`, so this uses POSIX shared memory: the object is
/// unnamed, memory-only and read-only for the child, which receives it on FD 3
/// with `FD_CLOEXEC` cleared. It is not sealed like Linux's memfd, but the
/// read-write descriptor is closed before the spawn and the name is gone, so
/// the capability cannot be extended or rewritten. Each agent command maps the
/// object again, so any number of commands can read it from offset 0.
#[cfg(target_os = "macos")]
fn spawn(
    program: &str,
    args: &[String],
    capability: &str,
    root: &str,
    group: &signals::ProcessGroup,
) -> Result<std::process::Child, HandleError> {
    use std::os::fd::AsRawFd;
    use std::os::unix::process::CommandExt;

    let handle = create_shared_handle(capability)?;
    let raw = handle.as_raw_fd();

    let mut command = std::process::Command::new(program);
    command
        .args(args)
        .current_dir(root)
        .env(LAUNCHER, std::process::id().to_string());
    group.configure(&mut command);
    unsafe {
        command.pre_exec(move || {
            if raw == HANDLE_FD {
                if libc::fcntl(HANDLE_FD, libc::F_SETFD, 0) < 0 {
                    return Err(io::Error::last_os_error());
                }
            } else if libc::dup2(raw, HANDLE_FD) < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let child = command.spawn().map_err(HandleError::Io)?;
    drop(handle);
    Ok(child)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn spawn(
    _program: &str,
    _args: &[String],
    _capability: &str,
    _root: &str,
) -> Result<std::process::Child, HandleError> {
    Err(HandleError::Unsupported)
}

/// Signals while a launched program runs. The program is the one the person sees,
/// so Ctrl-C is its business: this process must not end before it does, because
/// the session is closed only then. A request to end is passed on to it.
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod signals {
    use std::fs::{File, OpenOptions};
    use std::io;
    use std::os::fd::{AsRawFd, RawFd};
    use std::os::unix::process::CommandExt;
    use std::process::{Child, Command, ExitStatus};
    use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, Ordering};

    const BIT_TERM: u32 = 1 << 0;
    const BIT_HUP: u32 = 1 << 1;
    const BIT_INT: u32 = 1 << 2;
    const BIT_QUIT: u32 = 1 << 3;

    static CHILD: AtomicI32 = AtomicI32::new(0);
    static PENDING: AtomicU32 = AtomicU32::new(0);
    static OWN_GROUP: AtomicBool = AtomicBool::new(false);

    pub(super) struct ProcessGroup {
        isolated: bool,
        terminal: Option<File>,
        launcher_group: i32,
    }

    impl ProcessGroup {
        pub(super) fn new() -> Self {
            let launcher_group = unsafe { libc::getpgrp() };
            // An unattended wake has a supervisor that hard-stops its entire
            // group. Keep all descendants inside that supervised group.
            let isolated = std::env::var_os(super::WAKE_PROCESS_GROUP).as_deref()
                != Some(std::ffi::OsStr::new("1"));
            let terminal = if isolated {
                OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open("/dev/tty")
                    .ok()
            } else {
                None
            };
            Self {
                isolated,
                terminal,
                launcher_group,
            }
        }

        pub(super) fn configure(&self, command: &mut Command) {
            if !self.isolated {
                return;
            }
            command.process_group(0);
            if let Some(terminal) = &self.terminal {
                let fd = terminal.as_raw_fd();
                let launcher_group = self.launcher_group;
                // Runs before the handle setup, which can replace descriptor 3.
                // The child has already entered its own process group.
                unsafe {
                    command.pre_exec(move || {
                        if libc::tcgetpgrp(fd) == launcher_group {
                            set_foreground(fd, libc::getpgrp())?;
                        }
                        Ok(())
                    });
                }
            }
        }

        fn restore_terminal(&self, child: i32) {
            if let Some(terminal) = &self.terminal
                && unsafe { libc::tcgetpgrp(terminal.as_raw_fd()) } == child
            {
                let _ = set_foreground(terminal.as_raw_fd(), self.launcher_group);
            }
        }

        pub(super) fn failed_spawn(&self) {
            if let Some(terminal) = &self.terminal {
                let fd = terminal.as_raw_fd();
                let group = unsafe { libc::tcgetpgrp(fd) };
                if group > 0
                    && unsafe { libc::kill(-group, 0) } < 0
                    && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
                {
                    let _ = set_foreground(fd, self.launcher_group);
                }
            }
        }

        pub(super) fn wait(&self, child: &mut Child) -> io::Result<ExitStatus> {
            let pid = child.id() as i32;
            if !self.isolated {
                return child.wait();
            }
            loop {
                let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
                let options = libc::WEXITED | libc::WSTOPPED | libc::WNOWAIT;
                if unsafe { libc::waitid(libc::P_PID, pid as libc::id_t, &mut info, options) } < 0 {
                    let error = io::Error::last_os_error();
                    if error.kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    self.restore_terminal(pid);
                    watch(0);
                    return Err(error);
                }
                if info.si_code != libc::CLD_STOPPED {
                    self.restore_terminal(pid);
                    // Stop forwarding before we reap the group leader.
                    watch(0);
                    return child.wait();
                }
                // Consume the stop report without reaping an intervening exit.
                let options = libc::WSTOPPED | libc::WNOHANG;
                info = unsafe { std::mem::zeroed() };
                let status =
                    unsafe { libc::waitid(libc::P_PID, pid as libc::id_t, &mut info, options) };
                if status < 0 || info.si_code != libc::CLD_STOPPED {
                    continue;
                }
                self.restore_terminal(pid);
                // The user's shell waits on the launcher, not on its child.
                unsafe { libc::raise(libc::SIGSTOP) };
                if let Some(terminal) = &self.terminal
                    && unsafe { libc::tcgetpgrp(terminal.as_raw_fd()) } == self.launcher_group
                {
                    let _ = set_foreground(terminal.as_raw_fd(), pid);
                }
                unsafe { libc::kill(-pid, libc::SIGCONT) };
            }
        }
    }

    fn set_foreground(fd: RawFd, group: i32) -> io::Result<()> {
        unsafe {
            let mut set: libc::sigset_t = std::mem::zeroed();
            let mut previous: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut set);
            libc::sigaddset(&mut set, libc::SIGTTOU);
            let code = libc::pthread_sigmask(libc::SIG_BLOCK, &set, &mut previous);
            if code != 0 {
                return Err(io::Error::from_raw_os_error(code));
            }
            let result = if libc::tcsetpgrp(fd, group) == 0 {
                Ok(())
            } else {
                Err(io::Error::last_os_error())
            };
            libc::pthread_sigmask(libc::SIG_SETMASK, &previous, std::ptr::null_mut());
            result
        }
    }

    fn bit_for(signal: i32) -> u32 {
        match signal {
            libc::SIGTERM => BIT_TERM,
            libc::SIGHUP => BIT_HUP,
            libc::SIGINT => BIT_INT,
            libc::SIGQUIT => BIT_QUIT,
            _ => 0,
        }
    }

    fn drain_to(child: i32, send: impl Fn(i32, i32)) {
        let bits = PENDING.swap(0, Ordering::SeqCst);
        if bits & BIT_TERM != 0 {
            send(child, libc::SIGTERM);
        }
        if bits & BIT_HUP != 0 {
            send(child, libc::SIGHUP);
        }
        if bits & BIT_INT != 0 {
            send(child, libc::SIGINT);
        }
        if bits & BIT_QUIT != 0 {
            send(child, libc::SIGQUIT);
        }
    }

    fn kill_child(child: i32, signal: i32) {
        unsafe {
            let target = if OWN_GROUP.load(Ordering::SeqCst) {
                -child
            } else {
                child
            };
            libc::kill(target, signal);
        }
    }

    extern "C" fn from_the_keyboard(_signal: i32) {}

    extern "C" fn pass_on(signal: i32) {
        record_and_forward(signal, kill_child);
    }

    /// Record first, then load `CHILD`, matching `watch_with`'s store-then-swap
    /// order so a signal arriving on another thread can never be lost.
    pub(super) fn record_and_forward(signal: i32, send: impl Fn(i32, i32)) {
        PENDING.fetch_or(bit_for(signal), Ordering::SeqCst);
        let child = CHILD.load(Ordering::SeqCst);
        if child != 0 {
            drain_to(child, send);
        }
    }

    /// Before the program starts. Its own handling goes back to the default when
    /// it starts, and what the caller chose to ignore stays ignored.
    pub(super) fn prepare(group: &ProcessGroup) {
        OWN_GROUP.store(group.isolated, Ordering::SeqCst);
        let interrupt: extern "C" fn(i32) = if group.isolated {
            pass_on
        } else {
            from_the_keyboard
        };
        for (signal, handler) in [
            (libc::SIGINT, interrupt),
            (libc::SIGQUIT, interrupt),
            (libc::SIGTERM, pass_on),
            (libc::SIGHUP, pass_on),
        ] {
            unsafe {
                let mut action: libc::sigaction = std::mem::zeroed();
                if libc::sigaction(signal, std::ptr::null(), &mut action) != 0
                    || action.sa_sigaction == libc::SIG_IGN
                {
                    continue;
                }
                action = std::mem::zeroed();
                action.sa_sigaction = handler as *const () as libc::sighandler_t;
                action.sa_flags = libc::SA_RESTART;
                libc::sigemptyset(&mut action.sa_mask);
                libc::sigaction(signal, &action, std::ptr::null_mut());
            }
        }
    }

    pub(super) fn watch_with(child: i32, send: impl Fn(i32, i32)) {
        CHILD.store(child, Ordering::SeqCst);
        if child != 0 {
            drain_to(child, send);
        } else {
            PENDING.store(0, Ordering::SeqCst);
        }
    }

    pub fn watch(child: i32) {
        watch_with(child, kill_child);
    }
}

/// Run a program with the capability until it ends.
pub fn run_to_end(
    program: &str,
    args: &[String],
    capability: &str,
    root: &str,
) -> Result<io::Result<std::process::ExitStatus>, HandleError> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let group = signals::ProcessGroup::new();
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    signals::prepare(&group);
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let place = answer_commands(capability);
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let child = spawn(program, args, capability, root, &group);
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let child = spawn(program, args, capability, root);
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let child = child.inspect_err(|_| {
        signals::watch(0);
        group.failed_spawn();
        if let Some(place) = &place {
            let _ = std::fs::remove_file(place);
        }
    });
    let mut child = child?;
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    signals::watch(child.id() as i32);
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let status = group.wait(&mut child);
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let status = child.wait();
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    signals::watch(0);
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if let Some(place) = place {
        let _ = std::fs::remove_file(place);
    }
    Ok(status)
}

fn new_capability() -> String {
    format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple())
}

fn capability_hash(capability: &str) -> String {
    format!("{:x}", Sha256::digest(capability.as_bytes()))
}

fn valid_capability(capability: &str) -> bool {
    capability.len() == 64 && capability.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn epoch_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn invalid_ttl() -> ErrorBody {
    ErrorBody::invalid_ttl()
}

fn session_limit() -> ErrorBody {
    ErrorBody::session_limit()
}

fn session_invalid() -> ErrorBody {
    ErrorBody::session_invalid()
}

fn session_expired() -> ErrorBody {
    ErrorBody::session_expired()
}

fn session_revoked() -> ErrorBody {
    ErrorBody::session_revoked()
}

fn unknown_session() -> ErrorBody {
    ErrorBody::unknown_session()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identity() -> Identity {
        Identity {
            account_id: "local".into(),
            username: "synthetic-user".into(),
            hostname: "synthetic-host".into(),
            device_id: Uuid::new_v4().to_string(),
        }
    }

    fn context() -> Context {
        Context {
            channel_id: Uuid::new_v4().to_string(),
            channel: "cleanroom".into(),
            generation: 3,
            agent_id: Uuid::new_v4().to_string(),
            agent: "infra".into(),
            binding: Uuid::new_v4().to_string(),
            desired: "running".into(),
            root: "/tmp/workspace".into(),
            profile: None,
            profile_id: None,
            remote_channel_id: None,
            organisation_id: None,
            connection: None,
        }
    }

    #[test]
    fn grants_carry_the_verified_identity() {
        let mut sessions = Sessions::default();
        let identity = identity();
        let (grant, _) = sessions.create(&context(), &identity, 60).expect("session");
        assert_eq!(grant.account_id, identity.account_id);
        assert_eq!(grant.username, identity.username);
        assert_eq!(grant.hostname, identity.hostname);
        assert_eq!(grant.device_id, identity.device_id);
        assert!(!grant.session_id.is_empty());
    }

    #[test]
    fn local_identity_is_local_and_unknown_without_host_reads() {
        let state = std::env::temp_dir().join("postquay-local-identity-test");
        let first = local_device_id(&state);
        let second = local_device_id(&state);
        assert_eq!(first, second, "the local device ID is deterministic");
        assert_eq!(first.len(), 36);
        assert_eq!(Uuid::parse_str(&first).unwrap().to_string(), first);
        assert_ne!(
            first,
            local_device_id(&std::env::temp_dir().join("postquay-local-identity-other")),
            "different state directories get different local device IDs"
        );

        let identity = Identity::local(&state);
        assert_eq!(identity.account_id, "local");
        assert_eq!(identity.username, "local");
        assert_eq!(
            identity.hostname, "unknown",
            "a local-only channel never records the host name"
        );
        assert_eq!(identity.device_id, first);
    }

    #[test]
    fn remote_identity_labels_stay_unknown_until_verified() {
        let identity = Identity::remote(Some("account-1"), Some("device-1"));
        assert_eq!(identity.account_id, "account-1");
        assert_eq!(identity.device_id, "device-1");
        assert_eq!(identity.username, "unknown");
        assert_eq!(identity.hostname, "unknown");

        let identity = Identity::remote(None, None);
        assert_eq!(identity.account_id, "unknown");
        assert_eq!(identity.device_id, "unknown");
        assert_eq!(identity.username, "unknown");
        assert_eq!(identity.hostname, "unknown");
    }

    #[test]
    fn capabilities_are_hashed_and_never_stored() {
        let mut sessions = Sessions::default();
        let (grant, capability) = sessions.create(&context(), &identity(), 60).unwrap();

        assert_eq!(sessions.len(), 1);
        assert!(!sessions.grants.contains_key(&capability));
        assert!(sessions.grants.contains_key(&capability_hash(&capability)));
        assert_eq!(grant.generation, 3);
        assert_eq!(grant.actions, ACTIONS);
        assert!((59..=60).contains(&grant.expires_in_seconds()));
        assert!(grant.issued_at_millis > 0);
        assert_eq!(
            grant.expires_at_epoch - grant.issued_at_millis / 1000,
            60,
            "the grant records when it was approved (F-051 causal window)"
        );
    }

    #[test]
    fn authorize_requires_the_exact_capability() {
        let mut sessions = Sessions::default();
        let (_, capability) = sessions.create(&context(), &identity(), 60).unwrap();

        assert!(sessions.authorize(&capability).is_ok());
        assert_eq!(
            sessions.authorize(&new_capability()).unwrap_err().code,
            "session_invalid"
        );
        assert_eq!(
            sessions.authorize("not-a-capability").unwrap_err().code,
            "session_invalid"
        );
    }

    /// Every `postquay run` ends its session when the command does. Many short
    /// commands must not lock the agent out.
    #[test]
    fn ended_sessions_do_not_use_up_the_limit() {
        let mut sessions = Sessions::default();
        for _ in 0..MAX_SESSIONS + 10 {
            let (grant, _) = sessions.create(&context(), &identity(), 60).unwrap();
            sessions.revoke(&grant.session_id).unwrap();
        }
        assert_eq!(sessions.grants.len(), MAX_SESSIONS);
        for _ in 0..MAX_SESSIONS {
            sessions.create(&context(), &identity(), 60).unwrap();
        }
        assert_eq!(
            sessions
                .create(&context(), &identity(), 60)
                .unwrap_err()
                .code,
            "session_limit"
        );
    }

    #[test]
    fn revoke_fails_closed_and_is_idempotent() {
        let mut sessions = Sessions::default();
        let (grant, capability) = sessions.create(&context(), &identity(), 60).unwrap();

        assert!(sessions.revoke(&grant.session_id).unwrap());
        assert!(!sessions.revoke(&grant.session_id).unwrap());
        assert_eq!(
            sessions.authorize(&capability).unwrap_err().code,
            "session_revoked"
        );
        assert_eq!(
            sessions
                .revoke(&Uuid::new_v4().to_string())
                .unwrap_err()
                .code,
            "unknown_session"
        );
    }

    #[test]
    fn expiry_and_revoked_cleanup_bound_the_store() {
        let mut sessions = Sessions::default();
        let (_, capability) = sessions.create(&context(), &identity(), 60).unwrap();
        let hash = capability_hash(&capability);
        sessions.grants.get_mut(&hash).unwrap().expires_at =
            Instant::now() - Duration::from_secs(1);

        assert_eq!(
            sessions.authorize(&capability).unwrap_err().code,
            "session_expired"
        );
        assert_eq!(sessions.len(), 0);

        let (grant, capability) = sessions.create(&context(), &identity(), 60).unwrap();
        sessions.revoke(&grant.session_id).unwrap();
        let hash = capability_hash(&capability);
        sessions.grants.get_mut(&hash).unwrap().revoked_at =
            Some(Instant::now() - Duration::from_secs(REVOKED_GRACE_SECONDS + 1));
        sessions.prune();
        assert_eq!(sessions.len(), 0);
    }

    #[test]
    fn check_reports_the_same_errors_as_authorize() {
        let mut sessions = Sessions::default();
        let (grant, capability) = sessions.create(&context(), &identity(), 60).unwrap();
        assert!(sessions.check(&grant.session_id).is_ok());

        sessions.revoke(&grant.session_id).unwrap();
        assert_eq!(
            sessions.check(&grant.session_id).unwrap_err().code,
            sessions.authorize(&capability).unwrap_err().code,
        );
        assert_eq!(
            sessions
                .check(&Uuid::new_v4().to_string())
                .unwrap_err()
                .code,
            "session_invalid"
        );

        let (expired, _) = sessions.create(&context(), &identity(), 60).unwrap();
        let expired_hash = sessions.by_id.get(&expired.session_id).cloned().unwrap();
        sessions.grants.get_mut(&expired_hash).unwrap().expires_at =
            Instant::now() - Duration::from_secs(1);
        assert_eq!(
            sessions.check(&expired.session_id).unwrap_err().code,
            "session_expired"
        );
    }

    #[test]
    fn ttl_is_bounded() {
        let mut sessions = Sessions::default();
        assert_eq!(
            sessions
                .create(&context(), &identity(), 0)
                .unwrap_err()
                .code,
            "invalid_ttl"
        );
        assert_eq!(
            sessions
                .create(&context(), &identity(), MAX_TTL_SECONDS + 1)
                .unwrap_err()
                .code,
            "invalid_ttl"
        );
        assert!(
            sessions
                .create(&context(), &identity(), MAX_TTL_SECONDS)
                .is_ok()
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn shared_memory_handle_is_re_readable() {
        use std::os::fd::AsRawFd;

        let capability = new_capability();
        let handle = create_shared_handle(&capability).expect("shared handle");
        for _ in 0..3 {
            assert_eq!(
                read_handle_at(handle.as_raw_fd()).as_deref(),
                Some(capability.as_str()),
                "each read starts at offset 0 and returns the same capability"
            );
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn writable_or_differently_sized_shared_memory_is_not_a_handle() {
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

        let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as usize;
        let expected = HANDLE_BYTES.next_multiple_of(page);
        for (size, writable) in [(expected, true), (expected + page, false)] {
            let name = format!("/pq{}", &Uuid::new_v4().simple().to_string()[..24]);
            let name = std::ffi::CString::new(name).unwrap();
            let flags = libc::O_CREAT | libc::O_EXCL | libc::O_RDWR;
            let rw = unsafe { libc::shm_open(name.as_ptr(), flags, 0o600) };
            assert!(rw >= 0);
            let rw = unsafe { OwnedFd::from_raw_fd(rw) };
            assert_eq!(
                unsafe { libc::ftruncate(rw.as_raw_fd(), size as libc::off_t) },
                0
            );
            let ro = unsafe { libc::shm_open(name.as_ptr(), libc::O_RDONLY, 0) };
            unsafe { libc::shm_unlink(name.as_ptr()) };
            assert!(ro >= 0);
            let ro = unsafe { OwnedFd::from_raw_fd(ro) };
            let line = format!("{HANDLE_PREFIX}{}\n", new_capability());
            unsafe {
                let mapped = libc::mmap(
                    std::ptr::null_mut(),
                    size,
                    libc::PROT_WRITE,
                    libc::MAP_SHARED,
                    rw.as_raw_fd(),
                    0,
                );
                assert_ne!(mapped, libc::MAP_FAILED);
                std::ptr::copy_nonoverlapping(line.as_ptr(), mapped.cast::<u8>(), line.len());
                libc::munmap(mapped, size);
            }
            let fd = if writable { &rw } else { &ro };
            assert!(read_handle_at(fd.as_raw_fd()).is_none());
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn unrelated_regular_file_is_not_a_shared_handle() {
        use std::os::fd::AsRawFd;

        let path = std::env::temp_dir().join(format!("pq-fake-handle-{}", Uuid::new_v4()));
        std::fs::write(&path, format!("{HANDLE_PREFIX}{}\n", "a".repeat(64)))
            .expect("fake handle file");
        let file = std::fs::File::open(&path).expect("open fake handle");
        assert!(
            read_handle_at(file.as_raw_fd()).is_none(),
            "an unrelated regular file is not a shared-memory handle"
        );
        drop(file);
        let _ = std::fs::remove_file(&path);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn writable_regular_file_is_not_a_shared_handle() {
        use std::os::fd::AsRawFd;

        let path = std::env::temp_dir().join(format!("pq-writable-handle-{}", Uuid::new_v4()));
        let line = format!("{HANDLE_PREFIX}{}\n", "a".repeat(64));
        let mut content = vec![0u8; HANDLE_BYTES];
        content[..line.len()].copy_from_slice(line.as_bytes());
        std::fs::write(&path, &content).expect("writable fake handle");
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .expect("open writable fake handle");
        assert!(
            read_handle_at(file.as_raw_fd()).is_none(),
            "a writable descriptor is not a session handle"
        );
        drop(file);
        let _ = std::fs::remove_file(&path);
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn early_signals_are_all_forwarded_without_racing_watch() {
        use std::sync::{Arc, Barrier, Mutex};

        signals::watch_with(0, |_, _| {});
        let seen = Arc::new(Mutex::new(Vec::new()));
        let record = |target: &Arc<Mutex<Vec<(i32, i32)>>>| {
            let target = Arc::clone(target);
            move |child, signal| target.lock().expect("lock").push((child, signal))
        };

        // Both distinct early signals survive until the child is registered.
        signals::record_and_forward(libc::SIGTERM, record(&seen));
        signals::record_and_forward(libc::SIGHUP, record(&seen));
        assert!(seen.lock().expect("lock").is_empty());
        signals::watch_with(42, record(&seen));
        let forwarded = seen.lock().expect("lock").clone();
        assert!(forwarded.contains(&(42, libc::SIGTERM)), "{forwarded:?}");
        assert!(forwarded.contains(&(42, libc::SIGHUP)), "{forwarded:?}");
        signals::watch_with(0, |_, _| {});

        // A signal arriving concurrently with `watch_with` is never lost.
        for _ in 0..200 {
            seen.lock().expect("lock").clear();
            let start = Arc::new(Barrier::new(2));
            let s2 = Arc::clone(&start);
            let seen2 = Arc::clone(&seen);
            let t = std::thread::spawn(move || {
                s2.wait();
                signals::record_and_forward(libc::SIGTERM, move |child, signal| {
                    seen2.lock().expect("lock").push((child, signal));
                });
            });
            start.wait();
            signals::watch_with(99, record(&seen));
            t.join().expect("signal thread");
            let forwarded = seen.lock().expect("lock").clone();
            assert_eq!(forwarded, vec![(99, libc::SIGTERM)]);
            signals::watch_with(0, |_, _| {});
        }
    }

    #[test]
    fn handle_errors_are_explicit() {
        assert_eq!(
            HandleError::Unsupported.to_string(),
            "session handles are not supported yet"
        );
    }
}

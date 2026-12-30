//! Windows named-pipe transport, peer SID checks and private state ACLs.

use super::{Error, IO_TIMEOUT, LOCK_FILE, REQUEST_LIMIT, RESPONSE_LIMIT, Result};
use sha2::{Digest, Sha256};
use std::fs::{File, OpenOptions};
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::AsRawHandle;
use std::path::{Component, Path, PathBuf, Prefix};
use std::ptr;
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Security::Authorization::*;
use windows_sys::Win32::Security::*;
use windows_sys::Win32::Storage::FileSystem::*;
use windows_sys::Win32::System::IO::*;
use windows_sys::Win32::System::Pipes::*;
use windows_sys::Win32::System::SystemServices::{ACCESS_ALLOWED_ACE_TYPE, ACCESS_DENIED_ACE_TYPE};
use windows_sys::Win32::System::Threading::*;
use windows_sys::core::{BOOL, PWSTR};

/// One-byte client acknowledgement. The server waits for it before it
/// disconnects the pipe, so a buffered response is never discarded.
const ACK: &[u8] = b"a";
const ACK_LIMIT: usize = 8;

pub struct Connection {
    handle: HANDLE,
    server: bool,
    /// Read budget for one response. Local commands keep `ANSWER_TIMEOUT`; a
    /// client raises it for a command answered by a profile worker.
    read_timeout: Duration,
    /// Dropped with the connection.
    kept: Option<Box<dyn Send>>,
}

// SAFETY: a `Connection` only owns a pipe handle, a role flag and a read
// budget. Handles may be used from any thread, and only one thread has the
// connection at a time: it is moved from the one that reads the request to the
// service thread, and from there to the one that sends the answer.
unsafe impl Send for Connection {}

impl Drop for Connection {
    fn drop(&mut self) {
        unsafe {
            if self.server {
                DisconnectNamedPipe(self.handle);
            }
            CloseHandle(self.handle);
        }
    }
}

impl Connection {
    /// Keep something for as long as this connection is open.
    pub fn keep(&mut self, value: Box<dyn Send>) {
        self.kept = Some(value);
    }

    /// Whether the client has closed its end of the pipe.
    pub fn is_gone(&self) -> bool {
        // SAFETY: the handle is open as long as `self`; every output is optional.
        let open = unsafe {
            PeekNamedPipe(
                self.handle,
                ptr::null_mut(),
                0,
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
            )
        };
        open == 0
            && matches!(
                io::Error::last_os_error().raw_os_error(),
                Some(code) if code == ERROR_BROKEN_PIPE as i32
                    || code == ERROR_PIPE_NOT_CONNECTED as i32
            )
    }

    pub fn send(&mut self, data: &[u8]) -> Result<()> {
        if data.len() > RESPONSE_LIMIT {
            return Err(Error::InvalidState("message exceeds size limit".into()));
        }
        overlapped_write(self.handle, data).map_err(Error::Io)
    }

    pub fn recv(&mut self, limit: usize) -> Result<Vec<u8>> {
        let mut buffer = vec![0u8; limit + 1];
        match overlapped_read(self.handle, &mut buffer, self.read_timeout) {
            Ok(read) => {
                if read > limit {
                    return Err(Error::InvalidState("message exceeds size limit".into()));
                }
                buffer.truncate(read);
                Ok(buffer)
            }
            Err(error) if error.raw_os_error() == Some(ERROR_MORE_DATA as i32) => {
                Err(Error::InvalidState("message exceeds size limit".into()))
            }
            Err(error) => Err(Error::Io(error)),
        }
    }

    /// Set this connection's read budget. A client raises it only for a
    /// command the daemon answers after a profile worker finishes; local
    /// commands keep `ANSWER_TIMEOUT`.
    pub fn set_read_timeout(&mut self, timeout: Duration) -> Result<()> {
        self.read_timeout = timeout;
        Ok(())
    }

    pub fn finish_send(&mut self) -> Result<()> {
        Ok(())
    }

    /// Confirm that the response has been read so the server can disconnect
    /// without discarding buffered pipe data.
    pub fn acknowledge(&mut self) -> Result<()> {
        if self.server {
            return Ok(());
        }
        overlapped_write(self.handle, ACK).map_err(Error::Io)
    }

    /// The server waits for the bounded acknowledgement before disconnecting.
    /// A client that goes away is not an error for the service loop.
    pub fn flush(&mut self) -> Result<()> {
        if !self.server {
            return Ok(());
        }
        let mut buffer = [0u8; ACK_LIMIT];
        match overlapped_read(self.handle, &mut buffer, self.read_timeout) {
            Ok(_) => Ok(()),
            Err(error)
                if matches!(
                    error.raw_os_error(),
                    Some(code) if code == ERROR_BROKEN_PIPE as i32
                        || code == ERROR_PIPE_NOT_CONNECTED as i32
                        || code == ERROR_NO_DATA as i32
                ) =>
            {
                Ok(())
            }
            Err(error) => Err(Error::Io(error)),
        }
    }
}

pub struct Waker {
    name: Vec<u16>,
}

impl Waker {
    pub fn wake(self) {
        let _ = connect_to_name(&self.name);
    }
}

pub struct Listener {
    name: Vec<u16>,
    pending: Option<HANDLE>,
}

impl Listener {
    pub fn waker(&mut self) -> Result<Waker> {
        Ok(Waker {
            name: self.name.clone(),
        })
    }

    pub fn accept(&mut self) -> Result<Connection> {
        let handle = self
            .pending
            .take()
            .ok_or_else(|| Error::InvalidState("no pending pipe instance".into()))?;
        if let Err(_error) = unsafe { connect_pipe(handle) } {
            unsafe { CloseHandle(handle) };
            let next = create_pipe(&self.name, false).map_err(Error::Io)?;
            self.pending = Some(next);
            return Err(Error::Disconnected);
        }
        if let Err(_error) = unsafe { verify_peer_sid(handle, true) } {
            unsafe { CloseHandle(handle) };
            let next = create_pipe(&self.name, false).map_err(Error::Io)?;
            self.pending = Some(next);
            return Err(Error::PeerRejected);
        }
        let next = create_pipe(&self.name, false).map_err(|error| {
            unsafe { CloseHandle(handle) };
            Error::Io(error)
        })?;
        self.pending = Some(next);
        Ok(Connection {
            handle,
            server: true,
            read_timeout: IO_TIMEOUT,
            kept: None,
        })
    }

    pub fn close(self) {
        if let Some(handle) = self.pending {
            unsafe { CloseHandle(handle) };
        }
    }
}

pub fn bind(state: &Path) -> Result<Listener> {
    let name = pipe_name(state).map_err(Error::Io)?;
    let handle = create_pipe(&name, true).map_err(|error| {
        if matches!(
            error.raw_os_error(),
            Some(code) if code == ERROR_ACCESS_DENIED as i32 || code == ERROR_ALREADY_EXISTS as i32
        ) {
            Error::AlreadyRunning
        } else {
            Error::Io(error)
        }
    })?;
    Ok(Listener {
        name,
        pending: Some(handle),
    })
}

pub fn connect(state: &Path) -> Result<Connection> {
    let name = pipe_name(state).map_err(Error::Io)?;
    connect_to_name(&name)
}

fn connect_to_name(name: &[u16]) -> Result<Connection> {
    let deadline = Instant::now() + IO_TIMEOUT;
    loop {
        let handle = unsafe {
            CreateFileW(
                name.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                0,
                ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED,
                ptr::null_mut(),
            )
        };
        if handle != INVALID_HANDLE_VALUE {
            let mode = PIPE_READMODE_MESSAGE | PIPE_WAIT;
            if unsafe { SetNamedPipeHandleState(handle, &mode, ptr::null(), ptr::null()) } == 0 {
                let error = unsafe { GetLastError() };
                unsafe { CloseHandle(handle) };
                return Err(Error::Io(io::Error::from_raw_os_error(error as i32)));
            }
            if let Err(error) = unsafe { verify_peer_sid(handle, false) } {
                unsafe { CloseHandle(handle) };
                return Err(if error.kind() == io::ErrorKind::PermissionDenied {
                    Error::PeerRejected
                } else {
                    Error::Io(error)
                });
            }
            return Ok(Connection {
                handle,
                server: false,
                read_timeout: IO_TIMEOUT,
                kept: None,
            });
        }
        let error = unsafe { GetLastError() };
        if error == ERROR_PIPE_BUSY {
            if Instant::now() >= deadline {
                return Err(Error::Unavailable);
            }
            let wait = unsafe { WaitNamedPipeW(name.as_ptr(), IO_TIMEOUT.as_millis() as u32) };
            if wait == 0 {
                return Err(Error::Unavailable);
            }
            continue;
        }
        if error == ERROR_FILE_NOT_FOUND || error == ERROR_PATH_NOT_FOUND {
            return Err(Error::Unavailable);
        }
        return Err(Error::Io(io::Error::from_raw_os_error(error as i32)));
    }
}

pub fn ensure_state_dir(path: &Path, create: bool) -> Result<Option<PathBuf>> {
    validate_path(path)?;
    match std::fs::symlink_metadata(path) {
        Ok(metadata) => {
            if is_reparse(&metadata) {
                return Err(Error::InvalidState(
                    "state directory is a reparse point".into(),
                ));
            }
            if !metadata.is_dir() {
                return Err(Error::InvalidState("state path is not a directory".into()));
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            if !create {
                return Ok(None);
            }
            create_private_dir(path)?;
        }
        Err(error) => return Err(error.into()),
    }
    verify_private_dir(path)?;
    Ok(Some(path.to_path_buf()))
}

pub fn acquire_lock(state: &Path) -> Result<File> {
    let path = state.join(LOCK_FILE);
    refuse_reparse(&path, "lock file")?;
    let file = match OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .share_mode(0)
        .access_mode(GENERIC_READ | GENERIC_WRITE | WRITE_DAC)
        .open(&path)
    {
        Ok(file) => file,
        Err(error)
            if matches!(
                error.raw_os_error(),
                Some(code) if code == ERROR_SHARING_VIOLATION as i32 || code == ERROR_LOCK_VIOLATION as i32
            ) =>
        {
            return Err(Error::AlreadyRunning);
        }
        Err(error) => return Err(error.into()),
    };
    secure_handle(file.as_raw_handle() as HANDLE, false).map_err(Error::Io)?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(std::fs::TryLockError::WouldBlock) => Err(Error::AlreadyRunning),
        Err(std::fs::TryLockError::Error(error)) => Err(error.into()),
    }
}

pub fn refuse_reparse(path: &Path, label: &str) -> Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if is_reparse(&metadata) => {
            Err(Error::InvalidState(format!("{label} is a reparse point")))
        }
        Ok(_) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

fn validate_path(path: &Path) -> Result<()> {
    if !path.is_absolute() {
        return Err(Error::InvalidState("state path must be absolute".into()));
    }
    for component in path.components() {
        match component {
            Component::ParentDir => {
                return Err(Error::InvalidState(
                    "state path must not contain parent traversal".into(),
                ));
            }
            Component::Prefix(prefix) => match prefix.kind() {
                Prefix::UNC(..) | Prefix::VerbatimUNC(..) | Prefix::DeviceNS(..) => {
                    return Err(Error::InvalidState(
                        "state path must be a local drive path".into(),
                    ));
                }
                _ => {}
            },
            _ => {}
        }
    }
    for ancestor in path.ancestors() {
        match std::fs::symlink_metadata(ancestor) {
            Ok(metadata) if is_reparse(&metadata) => {
                return Err(Error::InvalidState(
                    "state path contains a reparse point".into(),
                ));
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

fn verify_private_dir(path: &Path) -> Result<()> {
    let metadata = std::fs::symlink_metadata(path)?;
    if is_reparse(&metadata) || !metadata.is_dir() {
        return Err(Error::InvalidState(
            "state directory must be a real directory".into(),
        ));
    }
    verify_private_acl(path).map_err(Error::Io)
}

fn is_reparse(metadata: &std::fs::Metadata) -> bool {
    metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

fn pipe_name(state: &Path) -> io::Result<Vec<u16>> {
    let sid = current_user_sid()?;
    let state_hash = short_hash(&state_bytes(state));
    let sid_hash = short_hash(sid.as_bytes());
    Ok(wide(&format!(r"\\.\pipe\postquay-{sid_hash}-{state_hash}")))
}

fn state_bytes(path: &Path) -> Vec<u8> {
    let mut bytes = Vec::new();
    for unit in path.as_os_str().encode_wide() {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    bytes
}

fn short_hash(value: &[u8]) -> String {
    let digest = format!("{:x}", Sha256::digest(value));
    digest[..16].to_owned()
}

fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Convert a wait budget into the millisecond count Windows accepts. Zero would
/// mean an infinite wait, so clamp to at least 1 ms.
fn millis(timeout: Duration) -> u32 {
    timeout.as_millis().clamp(1, u32::MAX as u128) as u32
}

fn wide_path(path: &Path) -> Vec<u16> {
    path.as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

fn create_pipe(name: &[u16], first: bool) -> io::Result<HANDLE> {
    unsafe {
        let (attributes, descriptor) = security_attributes(false)?;
        let mut flags = PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED;
        if first {
            flags |= FILE_FLAG_FIRST_PIPE_INSTANCE;
        }
        let handle = CreateNamedPipeW(
            name.as_ptr(),
            flags,
            PIPE_TYPE_MESSAGE | PIPE_READMODE_MESSAGE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            2,
            RESPONSE_LIMIT as u32,
            REQUEST_LIMIT as u32,
            0,
            &attributes,
        );
        let error = GetLastError();
        LocalFree(descriptor as HLOCAL);
        if handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::from_raw_os_error(error as i32));
        }
        Ok(handle)
    }
}

fn security_attributes(
    inheritable: bool,
) -> io::Result<(SECURITY_ATTRIBUTES, PSECURITY_DESCRIPTOR)> {
    let (descriptor, _) = user_dacl(inheritable)?;
    let attributes = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor,
        bInheritHandle: 0,
    };
    Ok((attributes, descriptor))
}

/// Build a protected DACL for the current user. Directories use object and
/// container inheritance so the journal and sidecar files inherit it.
fn user_dacl(inheritable: bool) -> io::Result<(PSECURITY_DESCRIPTOR, *mut ACL)> {
    let sid = current_user_sid()?;
    let sddl = if inheritable {
        format!("D:P(A;OICI;GA;;;{sid})")
    } else {
        format!("D:P(A;;GA;;;{sid})")
    };
    let sddl = wide(&sddl);
    let mut descriptor: PSECURITY_DESCRIPTOR = ptr::null_mut();
    let mut size = 0u32;
    unsafe {
        if ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            SDDL_REVISION_1,
            &mut descriptor,
            &mut size,
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }
        let mut present: BOOL = 0;
        let mut dacl: *mut ACL = ptr::null_mut();
        let mut defaulted: BOOL = 0;
        if GetSecurityDescriptorDacl(descriptor, &mut present, &mut dacl, &mut defaulted) == 0 {
            LocalFree(descriptor as HLOCAL);
            return Err(io::Error::last_os_error());
        }
        if present == 0 || dacl.is_null() {
            LocalFree(descriptor as HLOCAL);
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "security descriptor has no DACL",
            ));
        }
        Ok((descriptor, dacl))
    }
}

/// Create the state directory with a private inheritable DACL in one
/// operation. If another creator won the race, verify it without modifying
/// its ACL.
fn create_private_dir(path: &Path) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    unsafe {
        let (attributes, descriptor) = security_attributes(true)?;
        let name = wide_path(path);
        let created = CreateDirectoryW(name.as_ptr(), &attributes);
        let error = GetLastError();
        LocalFree(descriptor as HLOCAL);
        if created == 0 && error != ERROR_ALREADY_EXISTS {
            return Err(io::Error::from_raw_os_error(error as i32));
        }
    }
    Ok(())
}

fn secure_handle(handle: HANDLE, inheritable: bool) -> io::Result<()> {
    let (descriptor, dacl) = user_dacl(inheritable)?;
    let status = unsafe {
        SetSecurityInfo(
            handle,
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            ptr::null_mut(),
            ptr::null_mut(),
            dacl,
            ptr::null_mut(),
        )
    };
    unsafe { LocalFree(descriptor as HLOCAL) };
    if status != 0 {
        return Err(io::Error::from_raw_os_error(status as i32));
    }
    Ok(())
}

fn verify_private_acl(path: &Path) -> io::Result<()> {
    let current = current_user_sid()?;
    let name = wide_path(path);
    unsafe {
        let mut owner: PSID = ptr::null_mut();
        let mut dacl: *mut ACL = ptr::null_mut();
        let mut descriptor: PSECURITY_DESCRIPTOR = ptr::null_mut();
        let status = GetNamedSecurityInfoW(
            name.as_ptr(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            &mut owner,
            ptr::null_mut(),
            &mut dacl,
            ptr::null_mut(),
            &mut descriptor,
        );
        if status != 0 {
            return Err(io::Error::from_raw_os_error(status as i32));
        }
        let result = verify_owner_and_dacl(owner, dacl, descriptor, &current);
        LocalFree(descriptor as HLOCAL);
        result
    }
}

unsafe fn verify_owner_and_dacl(
    owner: PSID,
    dacl: *mut ACL,
    descriptor: PSECURITY_DESCRIPTOR,
    current: &str,
) -> io::Result<()> {
    let owner = unsafe { sid_to_string(owner)? };
    if !same_sid(&owner, current) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "state is owned by another user",
        ));
    }
    if dacl.is_null() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "state has no explicit DACL",
        ));
    }
    let mut control = 0u16;
    let mut revision = 0u32;
    if unsafe { GetSecurityDescriptorControl(descriptor, &mut control, &mut revision) } == 0 {
        return Err(io::Error::last_os_error());
    }
    if control & SE_DACL_PROTECTED == 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "state DACL is not protected",
        ));
    }
    let count = unsafe { (*dacl).AceCount };
    let mut user_allowed = false;
    for index in 0..count {
        let mut ace: *mut core::ffi::c_void = ptr::null_mut();
        if unsafe { GetAce(dacl, index as u32, &mut ace) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let header = unsafe { &*(ace as *const ACE_HEADER) };
        match header.AceType as u32 {
            ACCESS_ALLOWED_ACE_TYPE => {
                let allowed = unsafe { &*(ace as *const ACCESS_ALLOWED_ACE) };
                let sid = &allowed.SidStart as *const u32 as PSID;
                let sid = unsafe { sid_to_string(sid)? };
                if !same_sid(&sid, current) {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "state DACL grants access to another user",
                    ));
                }
                user_allowed = true;
            }
            ACCESS_DENIED_ACE_TYPE => {}
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "state DACL contains an unsupported ACE",
                ));
            }
        }
    }
    if !user_allowed {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "state DACL does not grant access to the current user",
        ));
    }
    Ok(())
}

fn current_user_sid() -> io::Result<String> {
    unsafe { process_user_sid(GetCurrentProcessId()) }
}

fn process_user_sid(pid: u32) -> io::Result<String> {
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if process.is_null() {
            return Err(io::Error::last_os_error());
        }
        let mut token: HANDLE = ptr::null_mut();
        if OpenProcessToken(process, TOKEN_QUERY, &mut token) == 0 {
            CloseHandle(process);
            return Err(io::Error::last_os_error());
        }
        let result = token_user_sid(token);
        CloseHandle(token);
        CloseHandle(process);
        result
    }
}

unsafe fn token_user_sid(token: HANDLE) -> io::Result<String> {
    let mut length = 0u32;
    unsafe {
        GetTokenInformation(token, TokenUser, ptr::null_mut(), 0, &mut length);
    }
    if length == 0 {
        return Err(io::Error::last_os_error());
    }
    let mut buffer = vec![0u64; (length as usize).div_ceil(8)];
    let buffer_length = (buffer.len() * 8) as u32;
    unsafe {
        if GetTokenInformation(
            token,
            TokenUser,
            buffer.as_mut_ptr() as *mut core::ffi::c_void,
            buffer_length,
            &mut length,
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }
        let user = &*(buffer.as_ptr() as *const TOKEN_USER);
        sid_to_string(user.User.Sid)
    }
}

unsafe fn sid_to_string(sid: PSID) -> io::Result<String> {
    unsafe {
        let mut pointer: PWSTR = ptr::null_mut();
        if ConvertSidToStringSidW(sid, &mut pointer) == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut length = 0usize;
        while *pointer.add(length) != 0 {
            length += 1;
        }
        let value = String::from_utf16_lossy(std::slice::from_raw_parts(pointer, length));
        LocalFree(pointer as HLOCAL);
        Ok(value)
    }
}

fn same_sid(peer: &str, current: &str) -> bool {
    peer == current
}

unsafe fn connect_pipe(handle: HANDLE) -> io::Result<()> {
    unsafe {
        let event = CreateEventW(ptr::null(), 1, 0, ptr::null());
        if event.is_null() {
            return Err(io::Error::last_os_error());
        }
        let mut overlapped = OVERLAPPED {
            hEvent: event,
            ..Default::default()
        };
        let connected = ConnectNamedPipe(handle, &mut overlapped);
        let error = GetLastError();
        let result = if connected == 0 && error != ERROR_PIPE_CONNECTED {
            if error != ERROR_IO_PENDING {
                Err(io::Error::from_raw_os_error(error as i32))
            } else {
                let wait = WaitForSingleObject(event, u32::MAX);
                if wait != WAIT_OBJECT_0 {
                    drain_overlapped(handle, &mut overlapped);
                    Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "pipe connection timed out",
                    ))
                } else {
                    let mut transferred = 0u32;
                    if GetOverlappedResult(handle, &overlapped, &mut transferred, 0) == 0 {
                        Err(io::Error::from_raw_os_error(GetLastError() as i32))
                    } else {
                        Ok(())
                    }
                }
            }
        } else {
            Ok(())
        };
        CloseHandle(event);
        result
    }
}

/// Cancel a pending overlapped operation and wait until it is complete before
/// the caller releases the OVERLAPPED structure, buffer or event handle.
unsafe fn drain_overlapped(handle: HANDLE, overlapped: &mut OVERLAPPED) {
    unsafe {
        CancelIoEx(handle, overlapped);
        let mut transferred = 0u32;
        GetOverlappedResult(handle, overlapped, &mut transferred, 1);
    }
}

unsafe fn verify_peer_sid(handle: HANDLE, server: bool) -> io::Result<()> {
    unsafe {
        let mut pid = 0u32;
        let result = if server {
            GetNamedPipeClientProcessId(handle, &mut pid)
        } else {
            GetNamedPipeServerProcessId(handle, &mut pid)
        };
        if result == 0 {
            return Err(io::Error::last_os_error());
        }
        let peer = process_user_sid(pid)?;
        let current = current_user_sid()?;
        if !same_sid(&peer, &current) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "pipe peer SID does not match the current user",
            ));
        }
        Ok(())
    }
}

fn overlapped_read(handle: HANDLE, buffer: &mut [u8], timeout: Duration) -> io::Result<usize> {
    unsafe {
        let event = CreateEventW(ptr::null(), 1, 0, ptr::null());
        if event.is_null() {
            return Err(io::Error::last_os_error());
        }
        let mut overlapped = OVERLAPPED {
            hEvent: event,
            ..Default::default()
        };
        let mut read = 0u32;
        let ok = ReadFile(
            handle,
            buffer.as_mut_ptr(),
            buffer.len() as u32,
            &mut read,
            &mut overlapped,
        );
        let result = if ok == 0 {
            let error = GetLastError();
            if error != ERROR_IO_PENDING {
                Err(io::Error::from_raw_os_error(error as i32))
            } else if WaitForSingleObject(event, millis(timeout)) != WAIT_OBJECT_0 {
                drain_overlapped(handle, &mut overlapped);
                Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "pipe read timed out",
                ))
            } else {
                let mut transferred = 0u32;
                if GetOverlappedResult(handle, &overlapped, &mut transferred, 0) == 0 {
                    Err(io::Error::from_raw_os_error(GetLastError() as i32))
                } else {
                    Ok(transferred as usize)
                }
            }
        } else {
            Ok(read as usize)
        };
        CloseHandle(event);
        result
    }
}

fn overlapped_write(handle: HANDLE, data: &[u8]) -> io::Result<()> {
    unsafe {
        let event = CreateEventW(ptr::null(), 1, 0, ptr::null());
        if event.is_null() {
            return Err(io::Error::last_os_error());
        }
        let mut overlapped = OVERLAPPED {
            hEvent: event,
            ..Default::default()
        };
        let mut written = 0u32;
        let ok = WriteFile(
            handle,
            data.as_ptr(),
            data.len() as u32,
            &mut written,
            &mut overlapped,
        );
        let result = if ok == 0 {
            let error = GetLastError();
            if error != ERROR_IO_PENDING {
                Err(io::Error::from_raw_os_error(error as i32))
            } else if WaitForSingleObject(event, millis(IO_TIMEOUT)) != WAIT_OBJECT_0 {
                drain_overlapped(handle, &mut overlapped);
                Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "pipe write timed out",
                ))
            } else {
                let mut transferred = 0u32;
                if GetOverlappedResult(handle, &overlapped, &mut transferred, 0) == 0 {
                    Err(io::Error::from_raw_os_error(GetLastError() as i32))
                } else if transferred as usize != data.len() {
                    Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "pipe write was incomplete",
                    ))
                } else {
                    Ok(())
                }
            }
        } else if written as usize != data.len() {
            Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "pipe write was incomplete",
            ))
        } else {
            Ok(())
        };
        CloseHandle(event);
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_read_budgets_to_milliseconds() {
        assert_eq!(millis(Duration::from_secs(2)), 2_000);
        assert_eq!(millis(Duration::from_secs(80)), 80_000);
        // Zero would wait forever; a zero budget is clamped to one millisecond.
        assert_eq!(millis(Duration::ZERO), 1);
    }

    #[test]
    fn rejects_a_different_user_sid() {
        let current = current_user_sid().unwrap();
        assert!(same_sid(&current, &current));
        assert!(!same_sid(&different_sid(&current), &current));
    }

    fn different_sid(sid: &str) -> String {
        let mut parts: Vec<String> = sid.split('-').map(str::to_owned).collect();
        if let Some(last) = parts.last_mut()
            && let Ok(value) = last.parse::<u64>()
        {
            *last = value.wrapping_add(1).to_string();
        }
        parts.join("-")
    }

    #[test]
    fn rejects_relative_and_unc_state_paths() {
        assert!(validate_path(Path::new(r"relative")).is_err());
        assert!(validate_path(Path::new(r"\\server\share")).is_err());
        assert!(validate_path(Path::new(r"C:\state\..\escape")).is_err());
    }

    #[test]
    fn accepts_a_long_local_state_path() {
        let path = Path::new(r"C:\Users\example\AppData\Local\Temp").join("x".repeat(140));
        assert!(validate_path(&path).is_ok());
    }

    #[test]
    fn directory_dacl_is_inheritable() {
        let (descriptor, dacl) = user_dacl(true).unwrap();
        unsafe {
            assert_eq!((*dacl).AceCount, 1);
            let mut ace: *mut core::ffi::c_void = ptr::null_mut();
            assert_ne!(GetAce(dacl, 0, &mut ace), 0);
            let header = &*(ace as *const ACE_HEADER);
            assert_eq!(header.AceType as u32, ACCESS_ALLOWED_ACE_TYPE);
            assert_ne!(header.AceFlags & OBJECT_INHERIT_ACE as u8, 0);
            assert_ne!(header.AceFlags & CONTAINER_INHERIT_ACE as u8, 0);
        }
        unsafe { LocalFree(descriptor as HLOCAL) };
    }

    #[test]
    fn secures_and_preserves_a_private_directory() {
        let dir = unique_temp_dir("pq-acl");
        assert!(!dir.exists());
        assert!(ensure_state_dir(&dir, true).unwrap().is_some());
        verify_private_dir(&dir).unwrap();

        // A second call must verify and preserve the existing directory.
        assert!(ensure_state_dir(&dir, true).unwrap().is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn unique_temp_dir(prefix: &str) -> PathBuf {
        std::env::temp_dir().join(format!("{prefix}-{}", uuid::Uuid::new_v4()))
    }
}

//! Native local IPC and private state helpers.
//!
//! Unix uses owner-only Unix sockets with peer UID checks and a short private
//! fallback for long state paths. Windows uses local-only named pipes with an
//! explicit user SID ACL and peer SID checks in both directions.

use std::fmt;
use std::io;
use std::time::Duration;

pub const PROTOCOL_VERSION: u64 = 1;
pub const REQUEST_LIMIT: usize = 256 * 1024;
pub const RESPONSE_LIMIT: usize = 1024 * 1024;
/// Default client and server read/write budget for one local request. A local
/// command answers within it.
pub const IO_TIMEOUT: Duration = Duration::from_secs(2);
/// How long a command waits for the local service to answer. A busy computer
/// can need several seconds, and giving up reports a failure for work that the
/// service then does.
pub const ANSWER_TIMEOUT: Duration = Duration::from_secs(10);
/// Client read budget for a command the daemon answers only after a profile
/// worker finishes. It is longer than `workers::WORKER_RESULT_TIMEOUT` (75 s),
/// which itself covers one 30 s HTTP call plus one refresh round trip, so the
/// daemon's own timeout answer normally reaches the client first.
pub const DEFERRED_READ_TIMEOUT: Duration = Duration::from_secs(80);
pub const LOCK_FILE: &str = "service.lock";
#[cfg_attr(not(unix), allow(dead_code))]
pub const SOCKET_FILE: &str = "service.sock";
pub const JOURNAL_FILE: &str = "journal.sqlite";

#[derive(Debug)]
pub enum Error {
    Io(io::Error),
    InvalidState(String),
    AlreadyRunning,
    Unavailable,
    PeerRejected,
    #[cfg_attr(not(windows), allow(dead_code))]
    Disconnected,
}

impl fmt::Display for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(formatter, "{error}"),
            Self::InvalidState(message) => write!(formatter, "{message}"),
            Self::AlreadyRunning => write!(formatter, "another service owns this state directory"),
            Self::Unavailable => write!(formatter, "the local service is not running"),
            Self::PeerRejected => write!(formatter, "the local peer is not the current user"),
            Self::Disconnected => write!(formatter, "the local client disconnected"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            _ => None,
        }
    }
}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

pub type Result<T> = std::result::Result<T, Error>;

/// True when a local read failed because its budget expired. Unix reports
/// `WouldBlock` for a socket read timeout; Windows reports `TimedOut`.
pub fn is_timeout(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
    )
}

#[cfg(unix)]
mod unix;
#[cfg(unix)]
#[allow(unused_imports)]
pub use unix::{
    Connection, Listener, Waker, acquire_lock, bind, bind_run, connect, connect_run,
    ensure_state_dir, refuse_reparse,
};

#[cfg(windows)]
mod windows;
#[cfg(windows)]
#[allow(unused_imports)]
pub use windows::{
    Connection, Listener, Waker, acquire_lock, bind, connect, ensure_state_dir, refuse_reparse,
};

#[cfg(not(any(unix, windows)))]
mod unsupported {
    use super::{Error, Result};
    use std::path::Path;

    pub struct Connection;
    pub struct Listener;
    pub struct Waker;

    impl Waker {
        pub fn wake(self) {}
    }

    impl Connection {
        pub fn keep(&mut self, _value: Box<dyn Send>) {}

        pub fn is_gone(&self) -> bool {
            true
        }

        pub fn send(&mut self, _data: &[u8]) -> Result<()> {
            Err(Error::InvalidState("local IPC is unsupported".into()))
        }

        pub fn recv(&mut self, _limit: usize) -> Result<Vec<u8>> {
            Err(Error::InvalidState("local IPC is unsupported".into()))
        }

        pub fn set_read_timeout(&mut self, _timeout: Duration) -> Result<()> {
            Ok(())
        }

        pub fn finish_send(&mut self) -> Result<()> {
            Ok(())
        }

        pub fn acknowledge(&mut self) -> Result<()> {
            Ok(())
        }

        pub fn flush(&mut self) -> Result<()> {
            Ok(())
        }
    }

    impl Listener {
        pub fn accept(&mut self) -> Result<Connection> {
            Err(Error::InvalidState("local IPC is unsupported".into()))
        }

        pub fn waker(&mut self) -> Result<Waker> {
            Ok(Waker)
        }

        pub fn close(self) {}
    }

    pub fn ensure_state_dir(_path: &Path, _create: bool) -> Result<Option<std::path::PathBuf>> {
        Err(Error::InvalidState("local IPC is unsupported".into()))
    }

    pub fn acquire_lock(_state: &Path) -> Result<std::fs::File> {
        Err(Error::InvalidState("local IPC is unsupported".into()))
    }

    pub fn refuse_reparse(_path: &Path, _label: &str) -> Result<()> {
        Ok(())
    }

    pub fn bind(_state: &Path) -> Result<Listener> {
        Err(Error::InvalidState("local IPC is unsupported".into()))
    }

    pub fn connect(_state: &Path) -> Result<Connection> {
        Err(Error::Unavailable)
    }
}

#[cfg(not(any(unix, windows)))]
pub use unsupported::{
    Connection, Listener, Waker, acquire_lock, bind, connect, ensure_state_dir, refuse_reparse,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognises_both_socket_and_pipe_timeout_kinds() {
        assert!(is_timeout(&io::Error::from(io::ErrorKind::TimedOut)));
        assert!(is_timeout(&io::Error::new(
            io::ErrorKind::WouldBlock,
            "socket read timeout"
        )));
        assert!(!is_timeout(&io::Error::from(
            io::ErrorKind::ConnectionReset
        )));
    }

    #[test]
    fn errors_do_not_expose_paths() {
        let error = Error::InvalidState("private state".into());
        assert_eq!(error.to_string(), "private state");
        assert!(!error.to_string().contains("peer"));
    }
}

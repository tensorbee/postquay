//! Terminal lifecycle for the live operator view and the offline demo (F-058).
//!
//! The guard records each step it actually entered (raw mode, hidden cursor,
//! alternate screen) and restores them in reverse order: leave the alternate
//! screen, show the cursor, disable raw mode, flush. A panic hook restores
//! before the previous hook runs, and Unix signal handlers write one byte to a
//! self-pipe and set an atomic flag instead of writing escape sequences. The
//! event loop checks both, so `SIGTERM`/`SIGHUP`/`SIGINT` never leave the
//! terminal unusable.
//!
//! Windows has no signal handler here (S11-O1 defers native Windows terminal
//! acceptance); the code still compiles and uses the same guard.

use crossterm::cursor::{Hide, Show};
use crossterm::terminal::{EnterAlternateScreen, LeaveAlternateScreen};
use ratatui::backend::CrosstermBackend;
use ratatui::{Terminal, TerminalOptions, Viewport};
use std::io::{self, Stdout, Write};
use std::sync::Once;
use std::sync::atomic::{AtomicBool, Ordering};

/// The largest inline viewport the guard asks for when the alternate screen is
/// unavailable. The live layout only needs 64×20, so a bounded height keeps
/// SSH sessions readable on tall terminals.
const MAX_INLINE_ROWS: u16 = 24;

pub type TuiTerminal = Terminal<CrosstermBackend<Stdout>>;

/// How the terminal loop ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunOutcome {
    /// The operator quit, detached or pressed `Ctrl-C`.
    Quit,
    /// A Unix signal arrived from outside the process.
    Signal(i32),
}

impl RunOutcome {
    /// The documented exit status: `Ctrl-C` 0, `SIGTERM` 143, `SIGHUP` 129.
    pub fn exit_code(self) -> u8 {
        match self {
            Self::Quit => 0,
            Self::Signal(signal) => signal_exit_code(signal),
        }
    }
}

/// `SIGTERM` 143 and `SIGHUP` 129; `SIGINT` matches `Ctrl-C` at 0.
pub fn signal_exit_code(signal: i32) -> u8 {
    match signal {
        #[cfg(unix)]
        libc::SIGTERM => 143,
        #[cfg(unix)]
        libc::SIGHUP => 129,
        #[cfg(unix)]
        libc::SIGINT => 0,
        _ => 1,
    }
}

/// Why the terminal could not be used.
#[derive(Debug)]
pub enum Error {
    /// Raw mode cannot be enabled: `tui_required`, exit 2, before drawing.
    Required,
    Io(io::Error),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Required => write!(f, "the terminal cannot enter raw mode"),
            Self::Io(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// One step of terminal setup, kept behind a trait so the restore order can be
/// proved with a fake writer that never touches a real terminal.
pub trait ScreenControl {
    fn enter_alternate(&mut self) -> io::Result<()>;
    fn leave_alternate(&mut self) -> io::Result<()>;
    fn hide_cursor(&mut self) -> io::Result<()>;
    fn show_cursor(&mut self) -> io::Result<()>;
    fn flush(&mut self) -> io::Result<()>;
}

pub trait RawModeControl {
    fn enable(&mut self) -> io::Result<()>;
    fn disable(&mut self) -> io::Result<()>;
}

pub struct Screen<W: Write> {
    out: W,
}

impl<W: Write> Screen<W> {
    pub fn new(out: W) -> Self {
        Self { out }
    }
}

impl<W: Write> ScreenControl for Screen<W> {
    fn enter_alternate(&mut self) -> io::Result<()> {
        crossterm::queue!(self.out, EnterAlternateScreen)?;
        self.out.flush()
    }

    fn leave_alternate(&mut self) -> io::Result<()> {
        crossterm::queue!(self.out, LeaveAlternateScreen)?;
        self.out.flush()
    }

    fn hide_cursor(&mut self) -> io::Result<()> {
        crossterm::queue!(self.out, Hide)?;
        self.out.flush()
    }

    fn show_cursor(&mut self) -> io::Result<()> {
        crossterm::queue!(self.out, Show)?;
        self.out.flush()
    }

    fn flush(&mut self) -> io::Result<()> {
        self.out.flush()
    }
}

pub struct CrosstermRawMode;

impl RawModeControl for CrosstermRawMode {
    fn enable(&mut self) -> io::Result<()> {
        crossterm::terminal::enable_raw_mode()
    }

    fn disable(&mut self) -> io::Result<()> {
        crossterm::terminal::disable_raw_mode()
    }
}

/// Process-wide record of the real terminal steps. The panic hook reads these
/// because it cannot borrow the guard; clearing them makes a second restore a
/// no-op even when the panic hook runs before the guard's `Drop`.
static RAW_ACTIVE: AtomicBool = AtomicBool::new(false);
static CURSOR_ACTIVE: AtomicBool = AtomicBool::new(false);
static ALT_ACTIVE: AtomicBool = AtomicBool::new(false);

/// Owns one terminal session and restores it exactly once.
pub struct TerminalGuard {
    screen: Box<dyn ScreenControl>,
    raw: Box<dyn RawModeControl>,
    entered_raw: bool,
    hidden_cursor: bool,
    alternate: bool,
    restored: bool,
    /// True for the real stdout guard, whose steps are mirrored in the global
    /// atomics read by the panic hook. A fake guard only uses its own fields.
    global: bool,
}

impl TerminalGuard {
    /// Enter raw mode, hide the cursor and (when requested) the alternate
    /// screen. A failed alternate-screen write falls back to inline mode; a
    /// failed raw-mode enable is `tui_required`.
    pub fn stdout(alternate: bool) -> Result<Self, Error> {
        let guard = Self::enter(
            Box::new(Screen::new(io::stdout())),
            Box::new(CrosstermRawMode),
            alternate,
            true,
        )?;
        Ok(guard)
    }

    fn enter(
        mut screen: Box<dyn ScreenControl>,
        mut raw: Box<dyn RawModeControl>,
        alternate: bool,
        global: bool,
    ) -> Result<Self, Error> {
        raw.enable().map_err(|_| Error::Required)?;
        let entered_raw = true;
        // Record raw mode before the next step so a panic in cursor hiding or
        // alternate-screen entry still restores it.
        if global {
            RAW_ACTIVE.store(entered_raw, Ordering::SeqCst);
        }
        let hidden_cursor = screen.hide_cursor().is_ok();
        if global {
            CURSOR_ACTIVE.store(hidden_cursor, Ordering::SeqCst);
        }
        let alternate = if alternate {
            screen.enter_alternate().is_ok()
        } else {
            false
        };
        if global {
            ALT_ACTIVE.store(alternate, Ordering::SeqCst);
        }
        Ok(Self {
            screen,
            raw,
            entered_raw,
            hidden_cursor,
            alternate,
            restored: false,
            global,
        })
    }

    /// Whether the alternate screen was actually entered. A failed enter falls
    /// back to inline mode and this stays false.
    pub fn alternate(&self) -> bool {
        self.alternate
    }

    /// Restore in reverse order. Best effort: a failing step does not stop the
    /// later steps. A second call writes nothing.
    pub fn restore(&mut self) {
        if self.restored {
            return;
        }
        self.restored = true;
        let (alternate, hidden_cursor, entered_raw) = if self.global {
            (
                ALT_ACTIVE.swap(false, Ordering::SeqCst),
                CURSOR_ACTIVE.swap(false, Ordering::SeqCst),
                RAW_ACTIVE.swap(false, Ordering::SeqCst),
            )
        } else {
            (self.alternate, self.hidden_cursor, self.entered_raw)
        };
        if alternate {
            let _ = self.screen.leave_alternate();
        }
        if hidden_cursor {
            let _ = self.screen.show_cursor();
        }
        if entered_raw {
            let _ = self.raw.disable();
        }
        let _ = self.screen.flush();
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        self.restore();
    }
}

/// The restore performed by the panic hook. It never borrows the guard.
fn restore_from_panic() {
    let alternate = ALT_ACTIVE.swap(false, Ordering::SeqCst);
    let hidden_cursor = CURSOR_ACTIVE.swap(false, Ordering::SeqCst);
    let entered_raw = RAW_ACTIVE.swap(false, Ordering::SeqCst);
    let mut screen = Screen::new(io::stdout());
    if alternate {
        let _ = screen.leave_alternate();
    }
    if hidden_cursor {
        let _ = screen.show_cursor();
    }
    if entered_raw {
        let _ = CrosstermRawMode.disable();
    }
    let _ = screen.flush();
}

/// Install the restoring panic hook once, chained to the previous hook.
pub fn install_panic_hook() {
    static HOOK: Once = Once::new();
    HOOK.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            restore_from_panic();
            previous(info);
        }));
    });
}

/// Run `body` inside a guarded terminal session and always restore it. The
/// closure checks [`take_signal`] in its event loop.
///
/// `inline_query` is true when the terminal can answer the cursor-position
/// query that an inline viewport needs. When it is false (an unset or `dumb`
/// `TERM`) the guard uses the normal screen without the alternate screen and
/// without an inline anchor; a failed inline initialization falls back to the
/// same normal-screen viewport.
pub fn run<F>(alternate: bool, inline_query: bool, body: F) -> Result<RunOutcome, Error>
where
    F: FnOnce(&mut TuiTerminal) -> io::Result<RunOutcome>,
{
    install_panic_hook();
    #[cfg(unix)]
    signals::install()?;
    let mut guard = TerminalGuard::stdout(alternate)?;
    let result = (|| -> Result<RunOutcome, Error> {
        let (_columns, rows) = crossterm::terminal::size()?;
        let mut terminal = if guard.alternate() {
            Terminal::with_options(
                CrosstermBackend::new(io::stdout()),
                TerminalOptions {
                    viewport: Viewport::Fullscreen,
                },
            )
            .map_err(Error::Io)?
        } else if inline_query {
            match Terminal::with_options(
                CrosstermBackend::new(io::stdout()),
                TerminalOptions {
                    viewport: Viewport::Inline(rows.clamp(1, MAX_INLINE_ROWS)),
                },
            ) {
                Ok(terminal) => terminal,
                Err(_) => Terminal::with_options(
                    CrosstermBackend::new(io::stdout()),
                    TerminalOptions {
                        viewport: Viewport::Fullscreen,
                    },
                )
                .map_err(Error::Io)?,
            }
        } else {
            Terminal::with_options(
                CrosstermBackend::new(io::stdout()),
                TerminalOptions {
                    viewport: Viewport::Fullscreen,
                },
            )
            .map_err(Error::Io)?
        };
        body(&mut terminal).map_err(Error::Io)
    })();
    guard.restore();
    result
}

/// A pending Unix signal, drained from the self-pipe. Returns `None` on
/// Windows, where the guard is a no-op for signals (S11-O1).
pub fn take_signal() -> Option<i32> {
    #[cfg(unix)]
    {
        signals::take()
    }
    #[cfg(not(unix))]
    {
        None
    }
}

#[cfg(unix)]
mod signals {
    use std::io;
    use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};

    static INSTALLED: AtomicBool = AtomicBool::new(false);
    static WRITE_FD: AtomicI32 = AtomicI32::new(-1);
    static READ_FD: AtomicI32 = AtomicI32::new(-1);
    static PENDING: AtomicBool = AtomicBool::new(false);
    static SIGNAL: AtomicI32 = AtomicI32::new(0);

    extern "C" fn handler(signal: libc::c_int) {
        // Save and restore `errno` so a signal delivered while the interrupted
        // code inspects the last OS error cannot change its result.
        let saved_errno = unsafe { *errno_location() };
        SIGNAL.store(signal, Ordering::SeqCst);
        PENDING.store(true, Ordering::SeqCst);
        let fd = WRITE_FD.load(Ordering::Relaxed);
        if fd >= 0 {
            let byte = [1u8];
            // Async-signal-safe: one byte to a non-blocking pipe. No escape
            // sequence and no allocation.
            unsafe {
                libc::write(fd, byte.as_ptr().cast::<libc::c_void>(), 1);
            }
        }
        unsafe {
            *errno_location() = saved_errno;
        }
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    unsafe fn errno_location() -> *mut libc::c_int {
        unsafe { libc::__errno_location() }
    }

    #[cfg(any(target_os = "macos", target_os = "ios"))]
    unsafe fn errno_location() -> *mut libc::c_int {
        unsafe { libc::__error() }
    }

    #[cfg(not(any(
        target_os = "linux",
        target_os = "android",
        target_os = "macos",
        target_os = "ios"
    )))]
    unsafe fn errno_location() -> *mut libc::c_int {
        // Other Unix targets are not supported release targets; keep the module
        // compiling by using the POSIX `errno` accessor the libc crate exposes.
        unsafe { libc::__errno_location() }
    }

    fn set_flags(fd: libc::c_int) -> io::Result<()> {
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if flags < 0 {
            return Err(io::Error::last_os_error());
        }
        if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
            return Err(io::Error::last_os_error());
        }
        let fd_flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        if fd_flags < 0 {
            return Err(io::Error::last_os_error());
        }
        if unsafe { libc::fcntl(fd, libc::F_SETFD, fd_flags | libc::FD_CLOEXEC) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub fn install() -> io::Result<()> {
        if INSTALLED.load(Ordering::SeqCst) {
            return Ok(());
        }
        let mut fds = [0 as libc::c_int; 2];
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let setup = set_flags(fds[0])
            .and_then(|()| set_flags(fds[1]))
            .and_then(|()| {
                READ_FD.store(fds[0], Ordering::SeqCst);
                WRITE_FD.store(fds[1], Ordering::SeqCst);
                for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
                    let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
                    action.sa_sigaction = handler as *const () as usize;
                    action.sa_flags = 0;
                    unsafe {
                        libc::sigemptyset(&mut action.sa_mask);
                        if libc::sigaction(signal, &action, std::ptr::null_mut()) != 0 {
                            return Err(io::Error::last_os_error());
                        }
                    }
                }
                Ok(())
            });
        if let Err(error) = setup {
            READ_FD.store(-1, Ordering::SeqCst);
            WRITE_FD.store(-1, Ordering::SeqCst);
            unsafe {
                libc::close(fds[0]);
                libc::close(fds[1]);
            }
            return Err(error);
        }
        INSTALLED.store(true, Ordering::SeqCst);
        Ok(())
    }

    pub fn take() -> Option<i32> {
        let fd = READ_FD.load(Ordering::Relaxed);
        if fd >= 0 {
            let mut buffer = [0u8; 64];
            loop {
                let read = unsafe {
                    libc::read(fd, buffer.as_mut_ptr().cast::<libc::c_void>(), buffer.len())
                };
                if read > 0 {
                    continue;
                }
                if read < 0 {
                    let error = io::Error::last_os_error();
                    if error.kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                }
                break;
            }
        }
        let pending = PENDING.swap(false, Ordering::SeqCst);
        let signal = SIGNAL.swap(0, Ordering::SeqCst);
        if pending || signal != 0 {
            Some(if signal == 0 { libc::SIGINT } else { signal })
        } else {
            None
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn the_signal_handler_restores_errno() {
            let saved_errno = unsafe { *errno_location() };
            let saved_signal = SIGNAL.swap(0, Ordering::SeqCst);
            let saved_pending = PENDING.swap(false, Ordering::SeqCst);
            unsafe {
                *errno_location() = 4242;
            }
            handler(libc::SIGTERM);
            assert_eq!(
                unsafe { *errno_location() },
                4242,
                "the handler must not leak its own errno"
            );
            unsafe {
                *errno_location() = saved_errno;
            }
            SIGNAL.store(saved_signal, Ordering::SeqCst);
            PENDING.store(saved_pending, Ordering::SeqCst);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    #[derive(Clone)]
    struct Log(Rc<RefCell<Vec<&'static str>>>);

    impl Log {
        fn new() -> Self {
            Self(Rc::new(RefCell::new(Vec::new())))
        }

        fn push(&self, step: &'static str) {
            self.0.borrow_mut().push(step);
        }

        fn steps(&self) -> Vec<&'static str> {
            self.0.borrow().clone()
        }
    }

    struct FakeScreen {
        log: Log,
        fail_alternate: bool,
    }

    impl ScreenControl for FakeScreen {
        fn enter_alternate(&mut self) -> io::Result<()> {
            if self.fail_alternate {
                return Err(io::Error::other("no alternate screen"));
            }
            self.log.push("alt:on");
            Ok(())
        }

        fn leave_alternate(&mut self) -> io::Result<()> {
            self.log.push("alt:off");
            Ok(())
        }

        fn hide_cursor(&mut self) -> io::Result<()> {
            self.log.push("hide");
            Ok(())
        }

        fn show_cursor(&mut self) -> io::Result<()> {
            self.log.push("show");
            Ok(())
        }

        fn flush(&mut self) -> io::Result<()> {
            self.log.push("flush");
            Ok(())
        }
    }

    struct FakeRaw {
        log: Log,
        fail: bool,
    }

    impl RawModeControl for FakeRaw {
        fn enable(&mut self) -> io::Result<()> {
            if self.fail {
                return Err(io::Error::other("no raw mode"));
            }
            self.log.push("raw:on");
            Ok(())
        }

        fn disable(&mut self) -> io::Result<()> {
            self.log.push("raw:off");
            Ok(())
        }
    }

    fn guard(log: &Log, fail_alternate: bool) -> TerminalGuard {
        TerminalGuard::enter(
            Box::new(FakeScreen {
                log: log.clone(),
                fail_alternate,
            }),
            Box::new(FakeRaw {
                log: log.clone(),
                fail: false,
            }),
            true,
            false,
        )
        .expect("fake guard")
    }

    #[test]
    fn restore_runs_in_reverse_order_exactly_once() {
        let log = Log::new();
        let mut guard = guard(&log, false);
        assert!(guard.alternate());
        assert_eq!(log.steps(), vec!["raw:on", "hide", "alt:on"]);
        guard.restore();
        assert_eq!(
            log.steps(),
            vec![
                "raw:on", "hide", "alt:on", "alt:off", "show", "raw:off", "flush"
            ]
        );
        guard.restore();
        assert_eq!(
            log.steps(),
            vec![
                "raw:on", "hide", "alt:on", "alt:off", "show", "raw:off", "flush"
            ]
        );
    }

    #[test]
    fn failed_alternate_screen_falls_back_to_inline() {
        let log = Log::new();
        let mut guard = guard(&log, true);
        assert!(!guard.alternate());
        assert_eq!(log.steps(), vec!["raw:on", "hide"]);
        guard.restore();
        assert_eq!(
            log.steps(),
            vec!["raw:on", "hide", "show", "raw:off", "flush"]
        );
    }

    #[test]
    fn raw_mode_failure_is_tui_required_before_drawing() {
        let log = Log::new();
        let result = TerminalGuard::enter(
            Box::new(FakeScreen {
                log: log.clone(),
                fail_alternate: false,
            }),
            Box::new(FakeRaw {
                log: log.clone(),
                fail: true,
            }),
            true,
            false,
        );
        assert!(matches!(result, Err(Error::Required)));
        assert!(log.steps().is_empty(), "nothing is entered before raw mode");
    }

    #[cfg(unix)]
    #[test]
    fn signal_exit_codes_match_the_documented_status() {
        assert_eq!(RunOutcome::Quit.exit_code(), 0);
        assert_eq!(RunOutcome::Signal(2).exit_code(), 0);
        assert_eq!(RunOutcome::Signal(15).exit_code(), 143);
        assert_eq!(RunOutcome::Signal(1).exit_code(), 129);
    }
}

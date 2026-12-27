//! Shutdown signals for the server.
//!
//! Unix handles SIGTERM and Ctrl-C. Other platforms handle Ctrl-C; abrupt
//! termination is covered by the crash-recovery tests.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Signal {
    #[cfg_attr(not(unix), allow(dead_code))] // Constructed only by the Unix SIGTERM handler.
    Terminate,
    Interrupt,
}

impl Signal {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Terminate => "sigterm",
            Self::Interrupt => "ctrl_c",
        }
    }
}

/// Listens for stop signals from the moment it is created. Create it before
/// the server says it is ready: until then a signal ends the process at once,
/// without the ordered shutdown.
pub struct Signals {
    #[cfg(unix)]
    terminate: Option<tokio::signal::unix::Signal>,
    #[cfg(unix)]
    interrupt: Option<tokio::signal::unix::Signal>,
}

impl Signals {
    #[cfg(unix)]
    pub fn listen() -> Self {
        use tokio::signal::unix::{SignalKind, signal};
        let open = |kind, name| {
            signal(kind)
                .inspect_err(|error| tracing::warn!(%error, "{name} handler unavailable"))
                .ok()
        };
        Self {
            terminate: open(SignalKind::terminate(), "SIGTERM"),
            interrupt: open(SignalKind::interrupt(), "Ctrl-C"),
        }
    }

    #[cfg(not(unix))]
    pub fn listen() -> Self {
        Self {}
    }

    pub async fn recv(&mut self) -> Signal {
        #[cfg(unix)]
        {
            async fn next(signal: &mut Option<tokio::signal::unix::Signal>) {
                match signal {
                    Some(signal) => {
                        signal.recv().await;
                    }
                    None => std::future::pending().await,
                }
            }
            tokio::select! {
                () = next(&mut self.terminate) => Signal::Terminate,
                () = next(&mut self.interrupt) => Signal::Interrupt,
            }
        }
        #[cfg(not(unix))]
        {
            let _ = tokio::signal::ctrl_c().await;
            Signal::Interrupt
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signal_labels_are_stable() {
        assert_eq!(Signal::Terminate.as_str(), "sigterm");
        assert_eq!(Signal::Interrupt.as_str(), "ctrl_c");
    }
}

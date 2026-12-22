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

pub async fn wait_for_signal() -> Signal {
    #[cfg(unix)]
    {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut terminate) => {
                tokio::select! {
                    _ = terminate.recv() => Signal::Terminate,
                    _ = tokio::signal::ctrl_c() => Signal::Interrupt,
                }
            }
            Err(error) => {
                tracing::warn!(error = %error, "SIGTERM handler unavailable; waiting for Ctrl-C");
                let _ = tokio::signal::ctrl_c().await;
                Signal::Interrupt
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
        Signal::Interrupt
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

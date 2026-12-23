//! Ctrl+C, and what else tells a program that it should end.

use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};

/// Hears that the program should end, for example because its terminal was closed. Nothing gets lost
/// while nobody waits.
pub struct Signals(UnboundedReceiver<()>);

impl Signals {
    pub fn listen() -> Self {
        Self::start(true)
    }

    /// Ignores Ctrl+C: where it is a key, the signal is meant for another program that has the
    /// terminal for a while.
    pub fn without_interrupts() -> Self {
        Self::start(false)
    }

    fn start(interrupts: bool) -> Self {
        let (sender, receiver) = unbounded_channel();
        macro_rules! hear {
            ($signal:expr, $counts:expr) => {
                if let Ok(mut signal) = $signal {
                    let sender = sender.clone();
                    tokio::spawn(async move {
                        while signal.recv().await.is_some() {
                            if $counts && sender.send(()).is_err() {
                                break;
                            }
                        }
                    });
                }
            };
        }
        #[cfg(unix)]
        {
            use tokio::signal::unix::{SignalKind, signal};
            for kind in [SignalKind::interrupt(), SignalKind::terminate(), SignalKind::hangup()] {
                if !is_ignored(kind) {
                    hear!(signal(kind), interrupts || kind != SignalKind::interrupt());
                }
            }
        }
        #[cfg(windows)]
        {
            use tokio::signal::windows::{ctrl_break, ctrl_c, ctrl_close, ctrl_shutdown};
            hear!(ctrl_c(), interrupts);
            hear!(ctrl_break(), true);
            hear!(ctrl_close(), true);
            hear!(ctrl_shutdown(), true);
        }
        Self(receiver)
    }

    /// Resolves with the next signal.
    pub async fn next(&mut self) {
        if self.0.recv().await.is_none() {
            std::future::pending().await
        }
    }
}

/// Whether the program was started so that a signal does not reach it, as `nohup` does.
#[cfg(unix)]
fn is_ignored(kind: tokio::signal::unix::SignalKind) -> bool {
    // SAFETY: without a new action, this only writes the present one to `action`, for which zeros
    // are a valid value.
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        libc::sigaction(kind.as_raw_value(), std::ptr::null(), &mut action) == 0
            && action.sa_sigaction == libc::SIG_IGN
    }
}

//! Process-unique `StdioClaim` capability token and `RawTerminalGuard` for terminal restoration.

use std::io;

use rustix::stdio::stdin;
use rustix::termios::{OptionalActions, Termios, isatty, tcgetattr, tcsetattr};

/// Non-cloneable linear capability proving exclusive ownership of host stdio for this VMM.
#[derive(Debug)]
pub(crate) struct StdioClaim {
    _private: (),
}

impl StdioClaim {
    /// Mints the single stdio claim at `vmm-main` startup.
    pub(crate) fn mint() -> Self {
        Self { _private: () }
    }
}

/// Restores the host terminal's original `termios` settings on drop.
///
/// If stdin is not a TTY (e.g. pipes, CI, or unit tests), construction succeeds as a no-op so
/// tests and non-interactive invocations never fail with `ENOTTY`.
#[derive(Debug)]
pub(crate) struct RawTerminalGuard {
    saved: Option<Termios>,
}

impl RawTerminalGuard {
    /// Enters raw mode on stdin when it is a TTY, retaining the original settings for restoration.
    pub(crate) fn enter_raw(_claim: &StdioClaim) -> io::Result<Self> {
        let fd = stdin();
        if !isatty(fd) {
            return Ok(Self { saved: None });
        }
        let original = tcgetattr(fd).map_err(io::Error::from)?;
        let mut raw = original.clone();
        raw.make_raw();
        tcsetattr(fd, OptionalActions::Now, &raw).map_err(io::Error::from)?;
        Ok(Self {
            saved: Some(original),
        })
    }
}

impl Drop for RawTerminalGuard {
    fn drop(&mut self) {
        if let Some(original) = self.saved.take() {
            let _ = tcsetattr(stdin(), OptionalActions::Now, &original);
        }
    }
}

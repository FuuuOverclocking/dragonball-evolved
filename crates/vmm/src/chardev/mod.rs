//! Host character-device endpoint owners (`Stdio`, `Unix`, `Null`, and test pipes).
//!
//! Device emulation (`arch/x86_64/legacy.rs`) holds pure UART state and never touches host fds;
//! `chardev` owns all non-serializable host I/O handles and terminal state.

mod endpoint;
mod terminal;

#[cfg(test)]
pub(crate) use self::endpoint::TestChardev;
pub(crate) use self::endpoint::{ChardevEndpoint, ChardevError, ChardevRx};
pub(crate) use self::terminal::{RawTerminalGuard, StdioClaim};

//! Pure decision layer of `vmm-main`.
//!
//! Each lifecycle state is a type. A transition is a method that consumes the state and returns a
//! [`Step`]: the effects for the shell to execute, and what comes next. Nothing here performs I/O,
//! reads the clock, or holds a thread, file descriptor or mapping.

mod configuring;
#[cfg(test)]
mod exhaustive_tests;
mod facts;
mod importing;
mod pausing;
mod running;
mod saving;
mod step;
mod stopping;
#[cfg(test)]
pub(crate) mod testing;
#[cfg(test)]
mod tests;
mod vmm;

use std::fmt;

/// How `vmm-main` ended: the converged exit facts, which determine the process exit code.
pub struct VmmExit {
    facts: ExitFacts,
}

impl VmmExit {
    pub(crate) fn new(facts: ExitFacts) -> Self {
        Self { facts }
    }

    /// Process exit code: `0` unless a fault was recorded.
    pub fn code(&self) -> u8 {
        derive_exit_code(&self.facts)
    }
}

impl fmt::Debug for VmmExit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.facts.fmt(f)
    }
}

pub use self::facts::HostSignal;
#[cfg(test)]
pub(crate) use self::facts::HostStopTrigger;
pub(crate) use self::facts::{
    Executor, ExitFacts, FaultFact, GuestExitEvent, StopCause, derive_exit_code,
};
#[cfg(test)]
pub(crate) use self::running::Running;
pub(crate) use self::running::Spawned;
pub(crate) use self::step::{Effect, Next, Step};
pub(crate) use self::stopping::AllExited;
pub(crate) use self::vmm::{Input, MachineInput, Vmm};

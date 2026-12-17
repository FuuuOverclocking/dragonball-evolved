mod facts;
mod stopping;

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
pub(crate) use self::facts::{
    Executor, ExitFacts, FaultFact, GuestExitEvent, HostStopTrigger, StopCause, derive_exit_code,
};
pub(crate) use self::stopping::{Action, AllExited, Event, Finished, Phase, Running, Step, step};

//! The machine runs and every executor it was started with is live.

use std::collections::BTreeSet;
use std::time::Instant;

use crate::lifecycle::facts::{Executor, ExitFacts, FaultFact, StopCause};
use crate::lifecycle::step::Step;
use crate::lifecycle::stopping::Stopping;
use crate::lifecycle::vmm::Vmm;

/// The machine runs; every tracked executor is live.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Running {
    executors: BTreeSet<Executor>,
}

/// What launching a machine produced.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Spawned {
    pub executors: BTreeSet<Executor>,
    /// Faults of the executors that could not be spawned.
    pub faults: ExitFacts,
}

impl Running {
    /// Tracks a freshly spawned machine; any spawn fault stops it at once.
    pub(crate) fn start(now: Instant, spawned: Spawned) -> Step {
        let Spawned { executors, faults } = spawned;
        let running = Self { executors };
        if faults == ExitFacts::default() {
            Step::to(Vmm::Running(running))
        } else {
            running.stop(now, faults)
        }
    }

    /// Stops the machine because of `facts`.
    pub(crate) fn stop(self, now: Instant, facts: ExitFacts) -> Step {
        Stopping::enter(self.executors, now, facts)
    }

    /// Stops the machine because an executor exited without being told to, which is a fault.
    pub(crate) fn exited(mut self, now: Instant, executor: Executor, panicked: bool) -> Step {
        self.executors.remove(&executor);
        let fault = if panicked {
            FaultFact::ExecutorPanicked(executor)
        } else {
            FaultFact::ExecutorExitedEarly(executor)
        };
        self.stop(now, ExitFacts::from(StopCause::Fault(fault)))
    }
}

//! The paused machine is being saved, which it does not notice.
//!
//! First every vCPU reports its state, which only its own thread can read. Then all of it is
//! written out in the background. The shell has the data, and the request to answer; what is here
//! is only how far that has got.
//!
//! # Invariants
//!
//! - **Nothing moves while saving:** the executors keep their target from the pause, and requests
//!   that would change it are refused.
//! - **One way back:** whether saving succeeds or not, the machine is [`Paused`] again.

use std::collections::BTreeSet;

use crate::lifecycle::facts::Executor;
use crate::lifecycle::pausing::Paused;
use crate::lifecycle::running::Live;
use crate::lifecycle::step::{Effect, Step};
use crate::lifecycle::vmm::Vmm;

/// Waits for the state of every vCPU, and then for the snapshot to be written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Saving {
    paused: Paused,
    /// The vCPUs that have not reported their state.
    pending: BTreeSet<Executor>,
}

impl Saving {
    /// Asks every vCPU of a paused machine for its state.
    pub(super) fn enter(paused: Paused) -> Step {
        let executors = paused.executors().iter();
        let saving = Self {
            pending: executors
                .filter(|executor| matches!(executor, Executor::Vcpu(_)))
                .copied()
                .collect(),
            paused,
        };
        Step::to(Vmm::Saving(saving))
    }

    /// Records that a vCPU reported its state; the last one lets the writing begin.
    pub(crate) fn captured(mut self, vcpu: Executor) -> Step {
        let was_pending = self.pending.remove(&vcpu);
        let complete = was_pending && self.pending.is_empty();
        let step = Step::to(Vmm::Saving(self));
        if complete {
            step.then(Effect::WriteSnapshot)
        } else {
            step
        }
    }

    /// Goes back to where the machine was.
    pub(crate) fn finish(self) -> Step {
        Step::to(Vmm::Paused(self.paused))
    }

    /// Goes on without a worker that has exited.
    pub(crate) fn lose_worker(self, worker: &Executor) -> Step {
        let paused = self.paused.without(worker);
        Step::to(Vmm::Saving(Self { paused, ..self }))
    }

    /// Gives up on saving, to stop the machine instead.
    pub(crate) fn into_live(self) -> Live {
        self.paused.into_live()
    }
}

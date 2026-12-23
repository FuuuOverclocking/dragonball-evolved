//! The machine is pausing or paused: every executor was told to park.
//!
//! Who waits for the pause is not part of the state, because it changes nothing here. The shell
//! tells them how the pause ended, in [`PauseWaiters`](crate::pause_waiters::PauseWaiters).
//!
//! # Invariants
//!
//! - **Complete pause:** [`Paused`] is entered only once every executor has parked in the current
//!   round, or is a worker that has exited. A report from an earlier round, which was called off,
//!   does not count, because its vCPU may have run since.

use std::collections::BTreeSet;

use crate::lifecycle::facts::Executor;
use crate::lifecycle::running::Live;
use crate::lifecycle::saving::Saving;
use crate::lifecycle::step::{Effect, Step};
use crate::lifecycle::vmm::Vmm;
use crate::vcpu::ParkEpoch;

/// Waits for every executor to park, for as long as that takes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Pausing {
    live: Live,
    /// The executors that have not parked in this round.
    pending: BTreeSet<Executor>,
}

/// Every executor has parked, and stays parked until told otherwise.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Paused(Live);

impl Pausing {
    /// Tells every executor of a running machine to park.
    pub(super) fn enter(live: Live) -> Step {
        let epoch = live.epoch.next();
        let pausing = Self {
            pending: live.executors.clone(),
            live: Live { epoch, ..live },
        };
        Step::to(Vmm::Pausing(pausing)).then(Effect::ParkAll(epoch))
    }

    /// Returns the executors that have not parked yet.
    pub(crate) fn pending(&self) -> &BTreeSet<Executor> {
        &self.pending
    }

    /// Records that an executor parked; the last one completes the pause.
    pub(crate) fn parked(mut self, executor: Executor, epoch: ParkEpoch) -> Step {
        if epoch == self.live.epoch {
            self.pending.remove(&executor);
        }
        self.converge()
    }

    /// Goes on without a worker that has exited, which cannot use guest memory anymore.
    pub(crate) fn lose_worker(mut self, worker: &Executor) -> Step {
        self.live.executors.remove(worker);
        self.pending.remove(worker);
        self.converge()
    }

    fn converge(self) -> Step {
        if self.pending.is_empty() {
            Step::to(Vmm::Paused(Paused(self.live))).then(Effect::FreezeClock)
        } else {
            Step::to(Vmm::Pausing(self))
        }
    }

    /// Gives up on the pause, to run or stop the machine instead.
    pub(crate) fn into_live(self) -> Live {
        self.live
    }
}

impl Paused {
    pub(crate) fn executors(&self) -> &BTreeSet<Executor> {
        &self.0.executors
    }

    /// Stays paused without a worker that has exited.
    pub(crate) fn lose_worker(self, worker: &Executor) -> Step {
        Step::to(Vmm::Paused(self.without(worker)))
    }

    pub(crate) fn without(mut self, worker: &Executor) -> Self {
        self.0.executors.remove(worker);
        self
    }

    /// Starts to save the machine.
    pub(crate) fn save(self) -> Step {
        Saving::enter(self)
    }

    pub(crate) fn into_live(self) -> Live {
        self.0
    }
}

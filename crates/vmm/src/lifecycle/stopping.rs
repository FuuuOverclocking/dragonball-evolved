//! The machine is stopping: every executor was told to exit, and the rest is convergence.
//!
//! # Invariants
//!
//! - **Single stop broadcast:** [`Effect::ExitAll`] is emitted only by [`Stopping::enter`], which
//!   consumes the state it leaves, so it is emitted at most once along any trace.
//! - **Absorbing shutdown:** Every transition out of [`Stopping`] leads to [`Stopping`] or ends the
//!   VMM.
//! - **Proof soundness:** [`AllExited`] has a private constructor and is minted only when no
//!   executor is pending, so the shell can release `HostMemory` only after every tracked executor
//!   has exited.
//! - **Order independence:** Stop causes and executor exits converge to the same [`ExitFacts`]
//!   regardless of interleaving.
//! - **Bounded stopping:** The deadline is set once, on entry, and never moves.

use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use primitive::VcpuId;

use crate::lifecycle::facts::{Executor, ExitFacts, FaultFact, StopCause};
use crate::lifecycle::step::{Effect, Step};
use crate::lifecycle::vmm::Vmm;

/// Bound on how long stopping waits for every executor to exit.
pub(super) const STOPPING_TIMEOUT: Duration = Duration::from_secs(10);

/// Every executor was told to exit; waits for the pending ones until the deadline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Stopping {
    facts: ExitFacts,
    pending: BTreeSet<Executor>,
    deadline: Instant,
}

/// Unforgeable proof token minted only when all tracked executors have exited.
///
/// The shell must present this token to unmap and release `HostMemory`.
#[derive(Debug)]
pub(crate) struct AllExited(());

impl Stopping {
    /// Starts stopping a machine whose `pending` executors are still live.
    pub(crate) fn enter(pending: BTreeSet<Executor>, now: Instant, facts: ExitFacts) -> Step {
        let stopping = Self {
            facts,
            pending,
            deadline: now + STOPPING_TIMEOUT,
        };
        if stopping.pending.is_empty() {
            stopping.converge()
        } else {
            Step::to(Vmm::Stopping(stopping)).then(Effect::ExitAll)
        }
    }

    /// Returns when stopping gives up waiting for the pending executors.
    pub(crate) fn deadline(&self) -> Instant {
        self.deadline
    }

    /// Records more causes; the first one already stopped the machine.
    pub(crate) fn stop(mut self, facts: ExitFacts) -> Step {
        self.facts = self.facts.merge(facts);
        self.converge()
    }

    /// Kicks a vCPU that started too late for [`Effect::ExitAll`] to kick it.
    pub(crate) fn started(self, vcpu: VcpuId) -> Step {
        self.converge().then(Effect::Kick(vcpu))
    }

    /// Records that an executor exited; the last one ends the VMM.
    pub(crate) fn exited(mut self, executor: Executor, panicked: bool) -> Step {
        self.pending.remove(&executor);
        if panicked {
            let fault = FaultFact::ExecutorPanicked(executor);
            self.facts = self.facts.with(StopCause::Fault(fault));
        }
        self.converge()
    }

    /// Gives up on the pending executors if the deadline has passed.
    pub(crate) fn on_deadline(self, now: Instant) -> Step {
        if now < self.deadline {
            self.converge()
        } else {
            self.time_out()
        }
    }

    /// Gives up on the pending executors, leaving guest memory mapped because they may still use
    /// it.
    pub(crate) fn time_out(self) -> Step {
        let fault = FaultFact::StoppingTimeout {
            lagging: self.pending,
        };
        Step::exit(self.facts.with(StopCause::Fault(fault))).then(Effect::Teardown(None))
    }

    /// Ends the VMM once no executor is pending.
    fn converge(self) -> Step {
        if self.pending.is_empty() {
            Step::exit(self.facts).then(Effect::Teardown(Some(AllExited(()))))
        } else {
            Step::to(Vmm::Stopping(self))
        }
    }
}

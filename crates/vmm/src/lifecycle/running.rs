//! The machine runs and every executor it was started with is live.

use std::collections::BTreeSet;
use std::time::Instant;

use api::{ApiError, ApiErrorKind, ApiResult, ReplyToken};

use crate::lifecycle::facts::{Executor, ExitFacts, FaultFact, StopCause};
use crate::lifecycle::pausing::Pausing;
use crate::lifecycle::step::{Effect, Step};
use crate::lifecycle::stopping::Stopping;
use crate::lifecycle::vmm::Vmm;
use crate::vcpu::ParkEpoch;

/// The executors of a machine that is not stopping, all of them live.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Live {
    pub executors: BTreeSet<Executor>,
    /// The current round of parking, or the last one while the machine runs.
    pub epoch: ParkEpoch,
}

impl Live {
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

    /// Lets every executor run, whether or not it has parked.
    pub(crate) fn run(self) -> Step {
        Step::to(Vmm::Running(Running(self))).then(Effect::RunAll)
    }
}

/// The machine runs; every executor is told to run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Running(Live);

/// What starting the executors of a new machine produced. They stand still until they are told to
/// run.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Spawned {
    pub executors: BTreeSet<Executor>,
    /// Faults of the executors that could not be spawned.
    pub faults: ExitFacts,
}

impl Spawned {
    /// Has the new machine run if `resume` says so, or else pause, and answers `reply` once it does.
    ///
    /// It makes no difference whether the machine has ever run, or in which process. If some of the
    /// executors are missing, it stops at once.
    pub(crate) fn begin(
        self,
        now: Instant,
        resume: bool,
        reply: ReplyToken<ApiResult<()>>,
    ) -> Step {
        match self.into_live() {
            Ok(live) if resume => live.run().then(Effect::Reply(reply, Ok(()))),
            // Like any other pause, this one takes until every executor says that it stands still.
            Ok(live) => Pausing::enter(live).then(Effect::AwaitPause(reply)),
            Err((live, faults)) => {
                let error = ApiError::new(
                    ApiErrorKind::Internal,
                    format_args!("the VM stopped before it ran: {faults:?}"),
                );
                live.stop(now, faults)
                    .then(Effect::Reply(reply, Err(error)))
            }
        }
    }

    /// Returns the executors of a machine that started without faults, or else also the faults,
    /// because of which it has to stop.
    pub(crate) fn into_live(self) -> Result<Live, (Live, ExitFacts)> {
        let Self { executors, faults } = self;
        let live = Live {
            executors,
            epoch: ParkEpoch::default(),
        };
        if faults == ExitFacts::default() {
            Ok(live)
        } else {
            Err((live, faults))
        }
    }
}

impl Running {
    pub(crate) fn into_live(self) -> Live {
        self.0
    }

    /// Goes on without a worker that has exited.
    pub(crate) fn lose_worker(mut self, worker: &Executor) -> Step {
        self.0.executors.remove(worker);
        Step::to(Vmm::Running(self))
    }

    /// Starts a new round of parking.
    pub(crate) fn pause(self) -> Step {
        Pausing::enter(self.0)
    }
}

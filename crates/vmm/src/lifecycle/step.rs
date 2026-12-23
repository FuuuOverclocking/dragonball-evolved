//! What a transition of the decision layer yields: effects for the shell to execute, and what
//! comes next.

use api::instance_info::{InstanceInfo, VmState};
use api::logger::LoggerConfig;
use api::snapshot::{RestoreVm, SaveSnapshot};
use api::{ApiError, ApiResult, ReplyToken, VmmRequest};

use crate::lifecycle::configuring::Launch;
use crate::lifecycle::facts::ExitFacts;
use crate::lifecycle::stopping::AllExited;
use crate::lifecycle::vmm::Vmm;
use crate::vcpu::{ParkEpoch, SlowReply};

/// Side effect a transition asks the `vmm-main` shell to execute.
///
/// Every reply owed ([`ReplyToken`], [`SlowReply`]) travels inside an effect. The decision layer
/// only moves it and the shell sends it, so nothing can be answered twice, and the order of a
/// reply relative to the other effects is part of the decision.
pub(crate) enum Effect {
    /// Answer a request with `result`.
    Reply(ReplyToken<ApiResult<()>>, ApiResult<()>),
    /// Answer `PauseVm` once the pause in progress has ended, or has taken too long.
    AwaitPause(ReplyToken<ApiResult<()>>),
    /// Refuse a request that the current state does not accept.
    Reject(VmmRequest, ApiError),
    /// Answer `GetInstanceInfo`; the shell adds the identity it holds.
    DescribeInstance(ReplyToken<ApiResult<InstanceInfo>>, VmState),
    /// Reconfigure the process logger and answer with the outcome.
    UpdateLogger(LoggerConfig, ReplyToken<ApiResult<()>>),
    /// Press the power button of the guest and answer with the outcome.
    PressPowerButton(ReplyToken<ApiResult<()>>),
    /// Have every vCPU leave the guest, and every worker give up its device, and report that they
    /// parked in this round.
    ParkAll(ParkEpoch),
    /// Stop the clocks of the guest, now that every executor has parked.
    FreezeClock,
    /// Have every vCPU and every worker go on, including the ones that have parked, and the clocks
    /// of the guest too if they were stopped.
    RunAll,
    /// Read a snapshot and build the machine from it, and keep the request until then.
    StartRestore(RestoreVm, ReplyToken<ApiResult<()>>),
    /// Ask every vCPU, all of which have parked, for its state, and keep the request to answer it
    /// once the machine is saved.
    StartSave(SaveSnapshot, ReplyToken<ApiResult<()>>),
    /// Write everything out, now that every vCPU has reported its state.
    WriteSnapshot,
    /// Call off what the VMM is busy with, and tell whoever asked for it that the VMM is shutting
    /// down.
    AbandonJob,
    /// Have every vCPU leave the guest and exit, and every worker finish its request and exit.
    ExitAll,
    /// Answer a vCPU waiting on a slow-path access.
    CompleteSlowExit(SlowReply),
    /// Release the machine. Guest memory is unmapped only with an [`AllExited`] proof; without one,
    /// stuck threads may still hold guest addresses, and process exit reclaims the mapping.
    Teardown(Option<AllExited>),
}

/// Outcome of one transition. The shell executes `effects` in order before it acts on `next`.
#[must_use]
pub(crate) struct Step {
    pub effects: Vec<Effect>,
    pub next: Next,
}

/// What follows a transition.
pub(crate) enum Next {
    /// Wait for the next input in this state.
    Continue(Vmm),
    /// Build the machine and pass the result to [`Launch::finish`] before taking any other input.
    Launch(Launch),
    /// The VMM is done.
    Exit(ExitFacts),
}

impl Step {
    fn new(next: Next) -> Self {
        Self {
            effects: Vec::new(),
            next,
        }
    }

    pub(crate) fn to(vmm: Vmm) -> Self {
        Self::new(Next::Continue(vmm))
    }

    pub(crate) fn launch(launch: Launch) -> Self {
        Self::new(Next::Launch(launch))
    }

    pub(crate) fn exit(facts: ExitFacts) -> Self {
        Self::new(Next::Exit(facts))
    }

    /// Appends `effect` after the ones already decided.
    pub(crate) fn then(mut self, effect: Effect) -> Self {
        self.effects.push(effect);
        self
    }
}

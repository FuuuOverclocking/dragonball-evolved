//! The current state of the VMM, and the dispatch of every input to it.
//!
//! [`Vmm`] only holds whichever state is current and picks the transition an input means there;
//! the transitions belong to the state types.
//!
//! # Invariants
//!
//! - **Every request is answered exactly once:** its reply token is moved into exactly one
//!   [`Effect`], or into the [`Launch`](super::configuring::Launch) that moves it into one. What the
//!   VMM is busy with for some time hands its token back in the [`Input`] that ends it.
//! - **One admission table:** [`Vmm::on_request`] is a single exhaustive match over states and
//!   requests, so a new state or request does not compile until its admission is decided, and a
//!   request cannot be admitted without a transition to run.
//! - **Refused requests change nothing:** a refusal yields the unchanged state and a single
//!   [`Effect::Reject`].

use std::collections::BTreeSet;
use std::time::Instant;

use api::instance_info::VmState;
use api::logger::UpdateLogger;
use api::machine::{SetCpus, SetMemoryMib};
use api::{ApiError, ApiErrorKind, ApiResult, ReplyToken, VmmOp, VmmRequest};
use primitive::VcpuId;

use crate::lifecycle::configuring::Configuring;
use crate::lifecycle::facts::{Executor, ExitFacts, HostSignal, HostStopTrigger, StopCause};
use crate::lifecycle::importing::Importing;
use crate::lifecycle::pausing::{Paused, Pausing};
use crate::lifecycle::running::{Running, Spawned};
use crate::lifecycle::saving::Saving;
use crate::lifecycle::step::{Effect, Step};
use crate::lifecycle::stopping::Stopping;
use crate::vcpu::{ParkEpoch, SlowReply};

/// The VMM in its current lifecycle state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Vmm {
    Configuring(Configuring),
    Importing(Importing),
    Running(Running),
    Pausing(Pausing),
    Paused(Paused),
    Saving(Saving),
    Stopping(Stopping),
}

impl Default for Vmm {
    fn default() -> Self {
        Self::Configuring(Configuring::default())
    }
}

/// Something `vmm-main` observed.
pub(crate) enum Input {
    Request(VmmRequest),
    /// Every client is gone, so no request can arrive anymore.
    RequestsClosed,
    /// Every host signal received so far, including ones seen before; never empty.
    Signals(BTreeSet<HostSignal>),
    Machine(MachineInput),
    /// The machine was built from a snapshot, or why not. Comes once for each
    /// [`Effect::StartRestore`], unless that was abandoned.
    Restored {
        reply: ReplyToken<ApiResult<()>>,
        built: ApiResult<Spawned>,
    },
    /// Saving the machine has ended, and how. Comes once for each [`Effect::StartSave`], unless that
    /// was abandoned.
    Saved {
        reply: ReplyToken<ApiResult<()>>,
        result: ApiResult<()>,
    },
    /// The time [`Vmm::deadline`] asked to be woken at.
    Deadline,
}

/// Something observed about the machine, after the shell did its part of it.
pub(crate) enum MachineInput {
    /// A vCPU waits for the answer to an access that has been emulated, which may stop the VM.
    SlowExit {
        stop: Option<StopCause>,
        reply: SlowReply,
    },
    /// An executor stopped for this round of parking, with nothing of its own in flight. For a
    /// worker that means that `vmm-main` has the core of its device.
    Parked {
        executor: Executor,
        epoch: ParkEpoch,
    },
    /// A vCPU reported its state, or that it cannot.
    Captured(VcpuId),
    Stop(StopCause),
    /// An executor thread exited and has been joined.
    Exited {
        executor: Executor,
        panicked: bool,
    },
    /// No report can arrive anymore. Each vCPU reports its exit before dropping its sender, so this
    /// comes after the last exit.
    ReportsClosed,
}

impl Vmm {
    pub(crate) fn vm_state(&self) -> VmState {
        match self {
            Self::Configuring(_) => VmState::Configuring,
            Self::Importing(_) => VmState::Importing,
            Self::Running(_) => VmState::Running,
            Self::Pausing(_) => VmState::Pausing,
            Self::Paused(_) => VmState::Paused,
            Self::Saving(_) => VmState::Saving,
            Self::Stopping(_) => VmState::Stopping,
        }
    }

    /// Returns when the shell must feed [`Input::Deadline`], if ever.
    pub(crate) fn deadline(&self) -> Option<Instant> {
        match self {
            Self::Configuring(_)
            | Self::Importing(_)
            | Self::Running(_)
            | Self::Pausing(_)
            | Self::Paused(_)
            | Self::Saving(_) => None,
            Self::Stopping(state) => Some(state.deadline()),
        }
    }

    /// Decides what `input`, observed at `now`, leads to.
    pub(crate) fn on_input(self, now: Instant, input: Input) -> Step {
        match (self, input) {
            (vmm, Input::Request(request)) => vmm.on_request(now, request),
            (vmm, Input::Machine(input)) => vmm.on_machine(now, input),
            // Causes merge idempotently, so signals seen before are harmless.
            (vmm, Input::Signals(signals)) => {
                let cause = |signal| StopCause::Host(HostStopTrigger::Signal(signal));
                vmm.stop(now, signals.into_iter().map(cause).collect())
            }
            // Nobody can configure or start the VM anymore.
            (Self::Configuring(state), Input::RequestsClosed) => state.stop(ExitFacts::default()),
            (Self::Importing(state), Input::RequestsClosed) => state.stop(ExitFacts::default()),
            (vmm, Input::RequestsClosed) => Step::to(vmm),
            (Self::Importing(state), Input::Restored { reply, built }) => {
                state.finish(now, reply, built)
            }
            (_, Input::Restored { .. }) => unreachable!("only a VMM that is importing gets there"),
            (Self::Saving(state), Input::Saved { reply, result }) => {
                state.finish().then(Effect::Reply(reply, result))
            }
            (_, Input::Saved { .. }) => unreachable!("only a VMM that is saving gets there"),
            (Self::Stopping(state), Input::Deadline) => state.on_deadline(now),
            (
                vmm @ (Self::Configuring(_)
                | Self::Importing(_)
                | Self::Running(_)
                | Self::Pausing(_)
                | Self::Paused(_)
                | Self::Saving(_)),
                Input::Deadline,
            ) => Step::to(vmm),
        }
    }

    /// Merges `facts` into the causes to stop, whatever the current state.
    fn stop(self, now: Instant, facts: ExitFacts) -> Step {
        match self {
            Self::Configuring(state) => state.stop(facts),
            Self::Importing(state) => state.stop(facts),
            Self::Running(state) => state.into_live().stop(now, facts),
            Self::Pausing(state) => state.into_live().stop(now, facts),
            Self::Paused(state) => state.into_live().stop(now, facts),
            Self::Saving(state) => state.into_live().stop(now, facts).then(Effect::AbandonJob),
            Self::Stopping(state) => state.stop(facts),
        }
    }

    fn on_request(self, now: Instant, request: VmmRequest) -> Step {
        match (self, request) {
            (vmm, VmmOp::GetInstanceInfo(_, reply)) => {
                let state = vmm.vm_state();
                Step::to(vmm).then(Effect::DescribeInstance(reply, state))
            }
            (vmm, VmmOp::UpdateLogger(UpdateLogger(config), reply)) => {
                Step::to(vmm).then(Effect::UpdateLogger(config, reply))
            }

            (Self::Configuring(state), VmmOp::SetCpus(SetCpus(cpus), reply)) => {
                state.edit(reply, |draft| draft.cpus = Some(cpus))
            }
            (Self::Configuring(state), VmmOp::SetMemoryMib(SetMemoryMib(mib), reply)) => {
                state.edit(reply, |draft| draft.memory_mib = Some(mib))
            }
            (Self::Configuring(state), VmmOp::SetBoot(boot, reply)) => {
                state.edit(reply, |draft| draft.boot = Some(boot.0))
            }
            (Self::Configuring(state), VmmOp::AddDisk(disk, reply)) => {
                state.edit(reply, |draft| draft.disks.push(disk.0))
            }
            (Self::Configuring(state), VmmOp::SetSerial(serial, reply)) => {
                state.edit(reply, |draft| draft.serial = Some(serial.0))
            }
            (Self::Configuring(state), VmmOp::AddVirtioConsole(console, reply)) => {
                state.edit(reply, |draft| draft.virtio_consoles.push(console.0))
            }
            (Self::Configuring(state), VmmOp::SetConsole(console, reply)) => {
                state.edit(reply, |draft| draft.console = Some(console.0))
            }
            (
                vmm @ (Self::Running(_)
                | Self::Pausing(_)
                | Self::Paused(_)
                | Self::Saving(_)
                | Self::Stopping(_)),
                request @ (VmmOp::SetCpus(..)
                | VmmOp::SetMemoryMib(..)
                | VmmOp::SetBoot(..)
                | VmmOp::AddDisk(..)
                | VmmOp::SetSerial(..)
                | VmmOp::AddVirtioConsole(..)
                | VmmOp::SetConsole(..)),
            ) => vmm.not_now(request, "the VM can only be configured before it is built"),

            (Self::Configuring(state), VmmOp::BuildVm(_, reply)) => state.build(false, reply),
            (Self::Configuring(state), VmmOp::StartVm(_, reply)) => state.build(true, reply),
            (
                vmm @ (Self::Running(_)
                | Self::Pausing(_)
                | Self::Paused(_)
                | Self::Saving(_)
                | Self::Stopping(_)),
                request @ (VmmOp::BuildVm(..) | VmmOp::StartVm(..)),
            ) => vmm.not_now(request, "there is a VM already; resume it if it is paused"),

            (Self::Configuring(state), VmmOp::RestoreVm(config, reply)) => {
                state.restore(config, reply)
            }
            (
                vmm @ (Self::Running(_)
                | Self::Pausing(_)
                | Self::Paused(_)
                | Self::Saving(_)
                | Self::Stopping(_)),
                request @ VmmOp::RestoreVm(..),
            ) => vmm.not_now(request, "the VMM has a VM already"),
            // Any of these may be possible once it turns out whether there is a VM.
            (
                vmm @ Self::Importing(_),
                request @ (VmmOp::SetCpus(..)
                | VmmOp::SetMemoryMib(..)
                | VmmOp::SetBoot(..)
                | VmmOp::AddDisk(..)
                | VmmOp::SetSerial(..)
                | VmmOp::AddVirtioConsole(..)
                | VmmOp::SetConsole(..)
                | VmmOp::BuildVm(..)
                | VmmOp::StartVm(..)
                | VmmOp::RestoreVm(..)
                | VmmOp::PauseVm(..)
                | VmmOp::ResumeVm(..)
                | VmmOp::SaveSnapshot(..)
                | VmmOp::PressPowerButton(..)
                | VmmOp::PowerOffVm(..)),
            ) => vmm.reject(
                request,
                ApiErrorKind::Busy,
                "the VM is being restored; wait until that is done, or shut down the VMM",
            ),

            // Asking for the state the VM is in already succeeds, so that clients can retry.
            (Self::Running(state), VmmOp::PauseVm(_, reply)) => {
                state.pause().then(Effect::AwaitPause(reply))
            }
            (vmm @ Self::Pausing(_), VmmOp::PauseVm(_, reply)) => {
                Step::to(vmm).then(Effect::AwaitPause(reply))
            }
            (vmm @ Self::Paused(_), VmmOp::PauseVm(_, reply))
            | (vmm @ Self::Running(_), VmmOp::ResumeVm(_, reply)) => {
                Step::to(vmm).then(Effect::Reply(reply, Ok(())))
            }
            // The VM stands still all the while.
            (vmm @ Self::Saving(_), VmmOp::PauseVm(_, reply)) => {
                Step::to(vmm).then(Effect::Reply(reply, Ok(())))
            }
            // Executors that have parked run again, and the others never stop.
            (Self::Pausing(state), VmmOp::ResumeVm(_, reply)) => {
                state.into_live().run().then(Effect::Reply(reply, Ok(())))
            }
            (Self::Paused(state), VmmOp::ResumeVm(_, reply)) => {
                state.into_live().run().then(Effect::Reply(reply, Ok(())))
            }
            (
                vmm @ (Self::Configuring(_) | Self::Stopping(_)),
                request @ (VmmOp::PauseVm(..) | VmmOp::ResumeVm(..)),
            ) => vmm.not_now(request, "there is no running VM to pause or resume"),

            (Self::Paused(state), VmmOp::SaveSnapshot(config, reply)) => {
                state.save().then(Effect::StartSave(config, reply))
            }
            (vmm @ Self::Pausing(_), request @ VmmOp::SaveSnapshot(..)) => {
                vmm.reject(request, ApiErrorKind::Busy, "the VM is still pausing")
            }
            (
                vmm @ (Self::Configuring(_) | Self::Running(_) | Self::Stopping(_)),
                request @ VmmOp::SaveSnapshot(..),
            ) => vmm.not_now(request, "only a paused VM can be saved"),
            (
                vmm @ Self::Saving(_),
                request @ (VmmOp::SaveSnapshot(..) | VmmOp::ResumeVm(..) | VmmOp::PowerOffVm(..)),
            ) => vmm.reject(
                request,
                ApiErrorKind::Busy,
                "the VM is being saved; wait until that is done, or shut down the VMM",
            ),

            (vmm @ Self::Running(_), VmmOp::PressPowerButton(_, reply)) => {
                Step::to(vmm).then(Effect::PressPowerButton(reply))
            }
            (
                vmm @ (Self::Configuring(_)
                | Self::Pausing(_)
                | Self::Paused(_)
                | Self::Saving(_)
                | Self::Stopping(_)),
                request @ VmmOp::PressPowerButton(..),
            ) => vmm.not_now(request, "only the guest of a running VM can react to it"),

            // Stopping requests are answered once the stop has been issued, not once it converges.
            (vmm @ (Self::Running(_) | Self::Paused(_)), VmmOp::PowerOffVm(_, reply)) => {
                let cause = StopCause::Host(HostStopTrigger::PowerOffVm);
                vmm.stop(now, ExitFacts::from(cause))
                    .then(Effect::Reply(reply, Ok(())))
            }
            (vmm @ Self::Pausing(_), request @ VmmOp::PowerOffVm(..)) => vmm.reject(
                request,
                ApiErrorKind::Busy,
                "the VM is pausing; resume it first, or shut down the VMM",
            ),
            (vmm @ (Self::Configuring(_) | Self::Stopping(_)), request @ VmmOp::PowerOffVm(..)) => {
                vmm.not_now(request, "there is no running VM to power off")
            }
            (vmm, VmmOp::ShutdownVmm(_, reply)) => {
                let cause = StopCause::Host(HostStopTrigger::ShutdownVmm);
                vmm.stop(now, ExitFacts::from(cause))
                    .then(Effect::Reply(reply, Ok(())))
            }

            (vmm, request @ VmmOp::HandoverState(..)) => vmm.reject(
                request,
                ApiErrorKind::Unsupported,
                "live upgrade is not supported yet",
            ),
        }
    }

    fn on_machine(self, now: Instant, input: MachineInput) -> Step {
        match (self, input) {
            (Self::Configuring(_) | Self::Importing(_), _) => {
                unreachable!("there is no machine yet")
            }
            // `Exit` is published before the vCPU is answered, so it observes its target the next
            // time it is interrupted.
            (vmm, MachineInput::SlowExit { stop, reply }) => match stop {
                Some(cause) => vmm.stop(now, ExitFacts::from(cause)),
                None => Step::to(vmm),
            }
            .then(Effect::CompleteSlowExit(reply)),
            (Self::Pausing(state), MachineInput::Parked { executor, epoch }) => {
                state.parked(executor, epoch)
            }
            // A report of a round that is already over.
            (
                vmm @ (Self::Running(_) | Self::Paused(_) | Self::Saving(_) | Self::Stopping(_)),
                MachineInput::Parked { .. },
            ) => Step::to(vmm),
            (Self::Saving(state), MachineInput::Captured(vcpu)) => {
                state.captured(Executor::Vcpu(vcpu))
            }
            // The stop came first.
            (vmm, MachineInput::Captured(_)) => Step::to(vmm),
            (vmm, MachineInput::Stop(cause)) => vmm.stop(now, ExitFacts::from(cause)),
            // A device that fails takes only itself down.
            (Self::Running(state), MachineInput::Exited { executor, panicked }) => match executor {
                Executor::Worker(_) => state.lose_worker(&executor),
                Executor::Vcpu(_) => state.into_live().exited(now, executor, panicked),
            },
            (Self::Pausing(state), MachineInput::Exited { executor, panicked }) => match executor {
                Executor::Worker(_) => state.lose_worker(&executor),
                Executor::Vcpu(_) => state.into_live().exited(now, executor, panicked),
            },
            (Self::Paused(state), MachineInput::Exited { executor, panicked }) => match executor {
                Executor::Worker(_) => state.lose_worker(&executor),
                Executor::Vcpu(_) => state.into_live().exited(now, executor, panicked),
            },
            (Self::Saving(state), MachineInput::Exited { executor, panicked }) => match executor {
                Executor::Worker(_) => state.lose_worker(&executor),
                Executor::Vcpu(_) => state
                    .into_live()
                    .exited(now, executor, panicked)
                    .then(Effect::AbandonJob),
            },
            (Self::Stopping(state), MachineInput::Exited { executor, panicked }) => {
                state.exited(executor, panicked)
            }
            (Self::Stopping(state), MachineInput::ReportsClosed) => state.time_out(),
            (
                vmm @ (Self::Running(_) | Self::Pausing(_) | Self::Paused(_) | Self::Saving(_)),
                MachineInput::ReportsClosed,
            ) => Step::to(vmm),
        }
    }

    /// Refuses a request that another state would accept.
    fn not_now(self, request: VmmRequest, message: &str) -> Step {
        let kind = match self {
            Self::Configuring(_)
            | Self::Running(_)
            | Self::Pausing(_)
            | Self::Paused(_)
            | Self::Saving(_) => ApiErrorKind::InvalidState,
            Self::Importing(_) => ApiErrorKind::Busy,
            Self::Stopping(_) => ApiErrorKind::ShuttingDown,
        };
        self.reject(request, kind, message)
    }

    fn reject(self, request: VmmRequest, kind: ApiErrorKind, message: &str) -> Step {
        Step::to(self).then(Effect::Reject(request, ApiError::new(kind, message)))
    }
}

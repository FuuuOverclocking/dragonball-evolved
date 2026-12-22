//! The current state of the VMM, and the dispatch of every input to it.
//!
//! [`Vmm`] only holds whichever state is current and picks the transition an input means there;
//! the transitions belong to the state types.
//!
//! # Invariants
//!
//! - **Every request is answered exactly once:** its reply token is moved into exactly one
//!   [`Effect`], or into the [`Launch`](super::configuring::Launch) that moves it into one.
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
use api::{ApiError, ApiErrorKind, VmmOp, VmmRequest};

use crate::lifecycle::configuring::Configuring;
use crate::lifecycle::facts::{Executor, ExitFacts, HostSignal, HostStopTrigger, StopCause};
use crate::lifecycle::pausing::{Paused, Pausing};
use crate::lifecycle::running::Running;
use crate::lifecycle::step::{Effect, Step};
use crate::lifecycle::stopping::Stopping;
use crate::vcpu::{ParkEpoch, SlowReply};

/// The VMM in its current lifecycle state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Vmm {
    Configuring(Configuring),
    Running(Running),
    Pausing(Pausing),
    Paused(Paused),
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
    /// An executor left the guest for this round of parking, with nothing of its own in flight.
    Parked {
        executor: Executor,
        epoch: ParkEpoch,
    },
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
            Self::Running(_) => VmState::Running,
            Self::Pausing(_) => VmState::Pausing,
            Self::Paused(_) => VmState::Paused,
            Self::Stopping(_) => VmState::Stopping,
        }
    }

    /// Returns when the shell must feed [`Input::Deadline`], if ever.
    pub(crate) fn deadline(&self) -> Option<Instant> {
        match self {
            Self::Configuring(_) | Self::Running(_) | Self::Pausing(_) | Self::Paused(_) => None,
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
            (vmm, Input::RequestsClosed) => Step::to(vmm),
            (Self::Stopping(state), Input::Deadline) => state.on_deadline(now),
            (
                vmm
                @ (Self::Configuring(_) | Self::Running(_) | Self::Pausing(_) | Self::Paused(_)),
                Input::Deadline,
            ) => Step::to(vmm),
        }
    }

    /// Merges `facts` into the causes to stop, whatever the current state.
    fn stop(self, now: Instant, facts: ExitFacts) -> Step {
        match self {
            Self::Configuring(state) => state.stop(facts),
            Self::Running(state) => state.into_live().stop(now, facts),
            Self::Pausing(state) => state.into_live().stop(now, facts),
            Self::Paused(state) => state.into_live().stop(now, facts),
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
                vmm @ (Self::Running(_) | Self::Pausing(_) | Self::Paused(_) | Self::Stopping(_)),
                request @ (VmmOp::SetCpus(..)
                | VmmOp::SetMemoryMib(..)
                | VmmOp::SetBoot(..)
                | VmmOp::AddDisk(..)
                | VmmOp::SetSerial(..)
                | VmmOp::AddVirtioConsole(..)
                | VmmOp::SetConsole(..)),
            ) => vmm.not_now(request, "the VM can only be configured before it starts"),

            (Self::Configuring(state), VmmOp::StartVm(_, reply)) => state.start(reply),
            (
                vmm @ (Self::Running(_) | Self::Pausing(_) | Self::Paused(_) | Self::Stopping(_)),
                request @ VmmOp::StartVm(..),
            ) => vmm.not_now(request, "the VM has already started"),

            // Workers cannot park yet, and a device that goes on changes the memory of the guest.
            (Self::Running(state), request @ VmmOp::PauseVm(..)) if state.has_workers() => {
                Self::Running(state).reject(
                    request,
                    ApiErrorKind::Unsupported,
                    "pausing a VM with virtio devices is not supported yet",
                )
            }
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

            (vmm, request @ VmmOp::BuildVm(..)) => vmm.reject(
                request,
                ApiErrorKind::Unsupported,
                "building without starting is not supported yet",
            ),
            (vmm, request @ VmmOp::HandoverState(..)) => vmm.reject(
                request,
                ApiErrorKind::Unsupported,
                "live upgrade is not supported yet",
            ),
        }
    }

    fn on_machine(self, now: Instant, input: MachineInput) -> Step {
        match (self, input) {
            (Self::Configuring(_), _) => unreachable!("no machine exists while configuring"),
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
                vmm @ (Self::Running(_) | Self::Paused(_) | Self::Stopping(_)),
                MachineInput::Parked { .. },
            ) => Step::to(vmm),
            (vmm, MachineInput::Stop(cause)) => vmm.stop(now, ExitFacts::from(cause)),
            // A device that fails takes only itself down. There are none with a worker in the
            // other states, except stopping.
            (
                Self::Running(state),
                MachineInput::Exited {
                    executor: executor @ Executor::Worker(_),
                    ..
                },
            ) => state.lose_worker(executor),
            (Self::Running(state), MachineInput::Exited { executor, panicked }) => {
                state.into_live().exited(now, executor, panicked)
            }
            (Self::Pausing(state), MachineInput::Exited { executor, panicked }) => {
                state.into_live().exited(now, executor, panicked)
            }
            (Self::Paused(state), MachineInput::Exited { executor, panicked }) => {
                state.into_live().exited(now, executor, panicked)
            }
            (Self::Stopping(state), MachineInput::Exited { executor, panicked }) => {
                state.exited(executor, panicked)
            }
            (Self::Stopping(state), MachineInput::ReportsClosed) => state.time_out(),
            (
                vmm @ (Self::Running(_) | Self::Pausing(_) | Self::Paused(_)),
                MachineInput::ReportsClosed,
            ) => Step::to(vmm),
        }
    }

    /// Refuses a request that another state would accept.
    fn not_now(self, request: VmmRequest, message: &str) -> Step {
        let kind = match self {
            Self::Configuring(_) | Self::Running(_) | Self::Pausing(_) | Self::Paused(_) => {
                ApiErrorKind::InvalidState
            }
            Self::Stopping(_) => ApiErrorKind::ShuttingDown,
        };
        self.reject(request, kind, message)
    }

    fn reject(self, request: VmmRequest, kind: ApiErrorKind, message: &str) -> Step {
        Step::to(self).then(Effect::Reject(request, ApiError::new(kind, message)))
    }
}

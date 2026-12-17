//! `vmm-main`: the single-threaded control loop that owns the VM.
//!
//! Every input (API request, host signal, machine event) is handled synchronously by a function
//! that consumes the current [`Vmm`] and returns the next one, so the loop never blocks on another
//! thread. Each request is answered in the handler that receives it: requests that stop the VM
//! reply once the stop has been issued, not once teardown converges.

use std::collections::BTreeSet;
use std::future::pending;
use std::io;
use std::ops::ControlFlow;
use std::time::Duration;

use api::instance_info::{InstanceInfo, VmState};
use api::logger::UpdateLogger;
use api::machine::{SetConsole, SetCpus, SetMemoryMib};
use api::{ApiError, ApiErrorKind, ApiResult, ReplyToken, VmmOp, VmmRequest};
use logger::{info_unlimited, warn_unlimited};

use crate::ProcessContext;
use crate::host::HostCapabilities;
use crate::kvm::KickSignal;
use crate::lifecycle::{ExitFacts, HostSignal, HostStopTrigger, StopCause, VmmExit};
use crate::machine::{
    BuildError, MachineEvent, MachineSpec, MachineSpecDraft, Progress, RunningMachine,
    build_pvh_machine,
};
use crate::vmm_server::VmmServer;

/// Bound on how long stopping waits for every executor to exit.
const STOPPING_TIMEOUT: Duration = Duration::from_secs(10);

/// Process-wide capabilities `vmm-main` needs to build and run a machine.
pub(crate) struct Shell {
    pub ctx: ProcessContext,
    pub kick: KickSignal,
    pub host: HostCapabilities,
}

/// What the VMM process holds.
#[allow(
    clippy::large_enum_variant,
    reason = "a single value that moves once per control-plane event"
)]
enum Vmm {
    /// No VM yet; configuration edits are accepted.
    Configuring(MachineSpecDraft),
    /// Owns a launched machine, running or, once a stop cause arrived, stopping.
    Owned(RunningMachine),
}

impl Vmm {
    fn state(&self) -> VmState {
        match self {
            Self::Configuring(_) => VmState::Configuring,
            Self::Owned(machine) if machine.is_stopping() => VmState::Stopping,
            Self::Owned(_) => VmState::Running,
        }
    }
}

enum Input {
    Request(VmmRequest),
    /// Every host signal received so far.
    Signals(BTreeSet<HostSignal>),
    Machine(MachineEvent),
    /// Every client is gone, so no request can arrive anymore.
    RequestsClosed,
}

/// Runs the VMM until it exits, then answers the requests still queued.
pub(crate) async fn run(mut server: VmmServer, shell: Shell) -> VmmExit {
    let mut vmm = Vmm::Configuring(MachineSpecDraft::default());
    let mut requests_open = true;
    let mut signals_open = true;
    let facts = loop {
        let input = tokio::select! {
            request = server.requests.recv(), if requests_open => match request {
                Some(request) => Input::Request(request),
                None => {
                    requests_open = false;
                    Input::RequestsClosed
                }
            },
            changed = server.signals.changed(), if signals_open => match changed {
                Ok(()) => Input::Signals(server.signals.borrow_and_update().clone()),
                Err(_) => {
                    signals_open = false;
                    continue;
                }
            },
            event = machine_event(&mut vmm) => Input::Machine(event),
        };
        match on_input(vmm, input, &shell) {
            ControlFlow::Continue(next) => vmm = next,
            ControlFlow::Break(facts) => break facts,
        }
    };

    server.requests.close();
    while let Some(request) = server.requests.recv().await {
        request.reject(ApiError::new(
            ApiErrorKind::ShuttingDown,
            "the VMM is exiting",
        ));
    }
    let exit = VmmExit::new(facts);
    info_unlimited!("VMM exiting with code {}: {exit:?}", exit.code());
    exit
}

async fn machine_event(vmm: &mut Vmm) -> MachineEvent {
    match vmm {
        Vmm::Owned(machine) => machine.next_event().await,
        Vmm::Configuring(_) => pending().await,
    }
}

fn on_input(vmm: Vmm, input: Input, shell: &Shell) -> ControlFlow<ExitFacts, Vmm> {
    match (vmm, input) {
        (vmm, Input::Request(request)) => on_request(vmm, request, shell),
        (Vmm::Configuring(_), Input::Signals(signals)) => ControlFlow::Break(
            signals
                .into_iter()
                .fold(ExitFacts::default(), |facts, signal| {
                    facts.with(signal_cause(signal))
                }),
        ),
        (Vmm::Owned(machine), Input::Signals(signals)) => {
            // Stop causes merge idempotently, so replaying signals seen before is harmless.
            let mut progress = Progress::Running(machine);
            for signal in signals {
                progress = match progress {
                    Progress::Running(machine) => machine.stop(signal_cause(signal)),
                    exited @ Progress::Exited(_) => exited,
                };
            }
            owned(progress)
        }
        (Vmm::Owned(machine), Input::Machine(event)) => owned(machine.on_event(event)),
        (Vmm::Configuring(_), Input::Machine(_)) => unreachable!("no machine while configuring"),
        // Nobody can configure or start the VM anymore.
        (Vmm::Configuring(_), Input::RequestsClosed) => ControlFlow::Break(ExitFacts::default()),
        (vmm @ Vmm::Owned(_), Input::RequestsClosed) => ControlFlow::Continue(vmm),
    }
}

fn signal_cause(signal: HostSignal) -> StopCause {
    StopCause::Host(HostStopTrigger::Signal(signal))
}

fn owned(progress: Progress) -> ControlFlow<ExitFacts, Vmm> {
    match progress {
        Progress::Running(machine) => ControlFlow::Continue(Vmm::Owned(machine)),
        Progress::Exited(facts) => ControlFlow::Break(facts),
    }
}

fn on_request(vmm: Vmm, request: VmmRequest, shell: &Shell) -> ControlFlow<ExitFacts, Vmm> {
    match request {
        VmmOp::GetInstanceInfo(_, reply) => {
            reply.send(Ok(InstanceInfo {
                id: shell.ctx.id.clone(),
                version: shell.ctx.version.clone(),
                state: vmm.state(),
            }));
            ControlFlow::Continue(vmm)
        }
        VmmOp::UpdateLogger(UpdateLogger(config), reply) => {
            let result = (shell.ctx.update_logger)(config)
                .map_err(|error| ApiError::new(ApiErrorKind::InvalidArgument, error));
            reply.send(result);
            ControlFlow::Continue(vmm)
        }
        VmmOp::SetCpus(SetCpus(cpus), reply) => edit(vmm, reply, |d| d.cpus = Some(cpus)),
        VmmOp::SetMemoryMib(SetMemoryMib(mib), reply) => {
            edit(vmm, reply, |d| d.memory_mib = Some(mib))
        }
        VmmOp::SetConsole(SetConsole(console), reply) => {
            edit(vmm, reply, |d| d.console = Some(console))
        }
        VmmOp::SetBoot(boot, reply) => edit(vmm, reply, |d| d.boot = Some(boot.0)),
        VmmOp::AddDisk(disk, reply) => edit(vmm, reply, |d| d.disks.push(disk.0)),
        VmmOp::BuildVm(_, reply) => {
            reply.reject(unsupported(
                "building without starting is not supported yet",
            ));
            ControlFlow::Continue(vmm)
        }
        VmmOp::StartVm(_, reply) => start(vmm, reply, shell),
        VmmOp::PowerOffVm(_, reply) => match vmm {
            Vmm::Owned(machine) if !machine.is_stopping() => {
                let progress = machine.stop(StopCause::Host(HostStopTrigger::PowerOffVm));
                reply.send(Ok(()));
                owned(progress)
            }
            vmm => {
                reply.reject(not_now(&vmm, "there is no running VM to power off"));
                ControlFlow::Continue(vmm)
            }
        },
        VmmOp::ShutdownVmm(_, reply) => {
            let cause = StopCause::Host(HostStopTrigger::ShutdownVmm);
            let next = match vmm {
                Vmm::Configuring(_) => ControlFlow::Break(ExitFacts::from(cause)),
                Vmm::Owned(machine) => owned(machine.stop(cause)),
            };
            reply.send(Ok(()));
            next
        }
        VmmOp::HandoverState(_, reply) => {
            reply.reject(unsupported("live upgrade is not supported yet"));
            ControlFlow::Continue(vmm)
        }
    }
}

fn unsupported(message: &str) -> ApiError {
    ApiError::new(ApiErrorKind::Unsupported, message)
}

/// Rejects a request that the current state does not accept.
fn not_now(vmm: &Vmm, message: &str) -> ApiError {
    let kind = match vmm.state() {
        VmState::Stopping => ApiErrorKind::ShuttingDown,
        _ => ApiErrorKind::InvalidState,
    };
    ApiError::new(kind, message)
}

/// Records a configuration edit in the draft; the draft is checked only when the VM starts.
///
/// The draft is owned by `vmm` alone, so editing it in place is the same as replacing it.
fn edit(
    vmm: Vmm,
    reply: ReplyToken<ApiResult<()>>,
    apply: impl FnOnce(&mut MachineSpecDraft),
) -> ControlFlow<ExitFacts, Vmm> {
    match vmm {
        Vmm::Configuring(mut draft) => {
            apply(&mut draft);
            reply.send(Ok(()));
            ControlFlow::Continue(Vmm::Configuring(draft))
        }
        vmm => {
            reply.reject(not_now(
                &vmm,
                "the VM can only be configured before it starts",
            ));
            ControlFlow::Continue(vmm)
        }
    }
}

fn start(vmm: Vmm, reply: ReplyToken<ApiResult<()>>, shell: &Shell) -> ControlFlow<ExitFacts, Vmm> {
    let draft = match vmm {
        Vmm::Configuring(draft) => draft,
        vmm => {
            reply.reject(not_now(&vmm, "the VM has already started"));
            return ControlFlow::Continue(vmm);
        }
    };
    match launch(&draft, shell) {
        Ok(Progress::Running(machine)) => {
            reply.send(Ok(()));
            ControlFlow::Continue(Vmm::Owned(machine))
        }
        Ok(Progress::Exited(facts)) => {
            reply.reject(ApiError::new(
                ApiErrorKind::Internal,
                format_args!("the VM stopped while starting: {facts:?}"),
            ));
            ControlFlow::Break(facts)
        }
        Err(error) => {
            warn_unlimited!("Failed to start the VM: {error}");
            reply.reject(error);
            ControlFlow::Continue(Vmm::Configuring(draft))
        }
    }
}

fn launch(draft: &MachineSpecDraft, shell: &Shell) -> ApiResult<Progress> {
    let spec = MachineSpec::from_draft(draft, &shell.host)?;
    let console = Box::new(io::stdout());
    let machine =
        build_pvh_machine(&shell.ctx.kvm_ctx, &shell.host, &spec, console).map_err(|error| {
            let kind = match error {
                BuildError::BootKernel(_) => ApiErrorKind::InvalidArgument,
                _ => ApiErrorKind::Internal,
            };
            ApiError::new(kind, format_args!("build the VM: {error}"))
        })?;
    info_unlimited!(
        "Starting the VM with {} vCPUs and {} MiB of memory",
        spec.vcpu_count(),
        spec.mem_size() >> 20
    );
    Ok(RunningMachine::start(machine, shell.kick, STOPPING_TIMEOUT))
}

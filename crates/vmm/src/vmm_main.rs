//! `vmm-main`: the single-threaded control loop that owns the VM.
//!
//! The loop is the shell around the pure decision layer in [`crate::lifecycle`]. It waits for the
//! next input (API request, host signal, machine report or deadline), lets the current state
//! decide, and executes the resulting effects in order. It never waits for another thread or
//! process to make progress, which is why guest console output goes through [`crate::console`].
//! Work that depends on the host kernel alone, such as building the machine, runs synchronously;
//! inputs that arrive meanwhile are delayed, not lost.

use std::collections::BTreeSet;
use std::ops::ControlFlow;
use std::time::{Duration, Instant};
use std::{future, io};

use api::instance_info::InstanceInfo;
use api::{ApiError, ApiErrorKind, ApiResult, VmmRequest};
use logger::{error_unlimited, info_unlimited, warn_unlimited};
use tokio::sync::{mpsc, watch};
use tokio::time;

use crate::ProcessContext;
use crate::console::{self, ConsoleThread};
use crate::host::HostCapabilities;
use crate::kvm::{KickSignal, KvmContext};
use crate::lifecycle::{
    Effect, ExitFacts, HostSignal, Input, MachineInput, Next, Spawned, Step, Vmm, VmmExit,
};
use crate::machine::{self, BuildError, MachineSpec, MachineSpecDraft, RunningMachine};
use crate::process_ctx::UpdateLoggerFn;
use crate::vmm_server::VmmServer;

/// How long an exiting VMM waits for the guest's last console output to be read.
const CONSOLE_DRAIN_TIMEOUT: Duration = Duration::from_secs(1);

/// Inputs from outside the machine. A source is `None` once it has closed.
struct Sources {
    requests: Option<mpsc::Receiver<VmmRequest>>,
    signals: Option<watch::Receiver<BTreeSet<HostSignal>>>,
}

/// What `vmm-main` holds to execute effects.
struct Shell {
    id: String,
    version: String,
    kvm_ctx: KvmContext,
    update_logger: UpdateLoggerFn,
    /// `Some` from a successful launch until teardown, which is as long as the decision layer is
    /// running or stopping.
    machine: Option<RunningMachine>,
    /// Writes out the console of the launched machine, and outlives it.
    console: Option<ConsoleThread>,
}

/// Runs the VMM until it exits, then winds down what outlives the machine.
#[tokio::main(flavor = "local")]
pub(crate) async fn run(server: VmmServer, ctx: ProcessContext) -> VmmExit {
    let mut sources = Sources {
        requests: Some(server.requests),
        signals: Some(ctx.signals.0),
    };
    let mut shell = Shell {
        id: ctx.id,
        version: ctx.version,
        kvm_ctx: ctx.kvm_ctx,
        update_logger: ctx.update_logger,
        machine: None,
        console: None,
    };
    let facts = drive(Vmm::default(), &mut shell, &mut sources).await;

    wind_down(sources.requests, shell.console).await;

    let exit = VmmExit::new(facts);
    if exit.code() == 0 {
        info_unlimited!("VMM exiting with {exit:?}");
    } else {
        error_unlimited!("VMM exiting with {exit:?}");
    }
    exit
}

/// Answers the requests still queued, then gives the `console` thread time to write out the guest's
/// last output.
async fn wind_down(requests: Option<mpsc::Receiver<VmmRequest>>, console: Option<ConsoleThread>) {
    if let Some(mut requests) = requests {
        requests.close();
        while let Some(request) = requests.recv().await {
            request.reject(ApiError::new(ApiErrorKind::ShuttingDown, "VMM is exiting"));
        }
    }
    if let Some(console) = console
        && !console.wait(CONSOLE_DRAIN_TIMEOUT)
    {
        warn_unlimited!("Nobody reads the guest console; its last output is lost");
    }
}

/// Feeds inputs to `vmm` until it decides to exit.
async fn drive(mut vmm: Vmm, shell: &mut Shell, sources: &mut Sources) -> ExitFacts {
    loop {
        let input = tokio::select! {
            biased;
            input = next_request(&mut sources.requests) => input,
            input = next_signals(&mut sources.signals) => input,
            input = next_machine_input(&mut shell.machine) => Input::Machine(input),
            () = sleep_until(vmm.deadline()) => Input::Deadline,
        };
        match shell.execute(vmm.on_input(Instant::now(), input)) {
            ControlFlow::Continue(next) => vmm = next,
            ControlFlow::Break(facts) => return facts,
        }
    }
}

async fn next_request(source: &mut Option<mpsc::Receiver<VmmRequest>>) -> Input {
    let Some(requests) = source else {
        return future::pending().await;
    };
    match requests.recv().await {
        Some(request) => Input::Request(request),
        None => {
            *source = None;
            Input::RequestsClosed
        }
    }
}

async fn next_signals(source: &mut Option<watch::Receiver<BTreeSet<HostSignal>>>) -> Input {
    if let Some(signals) = source {
        if signals.changed().await.is_ok() {
            return Input::Signals(signals.borrow_and_update().clone());
        }
        // The forwarder is gone, so no signal can arrive anymore.
        *source = None;
    }
    future::pending().await
}

async fn next_machine_input(machine: &mut Option<RunningMachine>) -> MachineInput {
    match machine {
        Some(machine) => machine.next_input().await,
        None => future::pending().await,
    }
}

async fn sleep_until(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => time::sleep_until(deadline.into()).await,
        None => future::pending().await,
    }
}

impl Shell {
    /// Executes `step`, and the launch it leads to if any, until the next input is needed.
    fn execute(&mut self, mut step: Step) -> ControlFlow<ExitFacts, Vmm> {
        loop {
            for effect in step.effects {
                self.apply(effect);
            }
            step = match step.next {
                Next::Continue(vmm) => return ControlFlow::Continue(vmm),
                Next::Exit(facts) => return ControlFlow::Break(facts),
                Next::Launch(launch) => {
                    let built = self
                        .launch(launch.draft())
                        .inspect_err(|error| warn_unlimited!("Failed to start the VM: {error}"));
                    launch.finish(Instant::now(), built)
                }
            };
        }
    }

    fn apply(&mut self, effect: Effect) {
        match effect {
            Effect::Reply(reply, result) => reply.send(result),
            Effect::Reject(request, error) => request.reject(error),
            Effect::DescribeInstance(reply, state) => reply.send(Ok(InstanceInfo {
                id: self.id.clone(),
                version: self.version.clone(),
                state,
            })),
            Effect::UpdateLogger(config, reply) => {
                let result = (self.update_logger)(config)
                    .map_err(|error| ApiError::new(ApiErrorKind::InvalidArgument, error));
                reply.send(result);
            }
            Effect::ExitAll => self.machine().exit_all(),
            Effect::Kick(vcpu) => self.machine().kick(vcpu),
            Effect::CompleteSlowExit(reply) => reply.send(),
            Effect::Teardown(proof) => self
                .machine
                .take()
                .expect("only a launched machine is torn down, once")
                .teardown(proof),
        }
    }

    fn machine(&self) -> &RunningMachine {
        self.machine
            .as_ref()
            .expect("machine effects are decided only while there is a machine")
    }

    /// Builds the machine `draft` describes and starts its vCPU threads.
    fn launch(&mut self, draft: &MachineSpecDraft) -> ApiResult<Spawned> {
        let kick =
            KickSignal::install().map_err(|error| ApiError::new(ApiErrorKind::Internal, error))?;
        let host = HostCapabilities::probe();
        let spec = MachineSpec::from_draft(draft, &host)?;
        let (console, console_thread) = console::spawn(io::stdout()).map_err(|error| {
            ApiError::new(
                ApiErrorKind::Internal,
                format_args!("start the console thread: {error}"),
            )
        })?;
        let machine = machine::build_pvh_machine(&self.kvm_ctx, &host, &spec, Box::new(console))
            .map_err(|error| {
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
        let (machine, spawned) = RunningMachine::start(machine, kick);
        self.machine = Some(machine);
        self.console = Some(console_thread);
        Ok(spawned)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::ops::ControlFlow;
    use std::time::{Duration, Instant};

    use api::boot::BootConfig;
    use tokio::sync::watch;

    use super::{Shell, Sources, drive};
    use crate::arch::x86_64::pvh;
    use crate::devices::serial::testing::CaptureConsole;
    use crate::host::HostCapabilities;
    use crate::kvm::{KickSignal, KvmContext};
    use crate::lifecycle::{self, ExitFacts, GuestExitEvent, HostSignal, HostStopTrigger, Running};
    use crate::machine::{self, MachineSpec, MachineSpecDraft, RunningMachine};

    const GUEST_MEMORY_MIB: u32 = 256;

    /// Boots the guest kernel and drives it to exit through the real loop.
    fn run_kernel(
        cpus: u32,
        pre_stop: Option<HostSignal>,
    ) -> Option<(ExitFacts, Vec<u8>, Duration)> {
        let Some(kernel) = pvh::tests::guest_kernel() else {
            eprintln!("skipping vmm_main test: no guest kernel image found");
            return None;
        };

        let ctx = KvmContext::from_dev_path("/dev/kvm").unwrap();
        let host = HostCapabilities::probe();
        let draft = MachineSpecDraft {
            cpus: Some(cpus),
            memory_mib: Some(GUEST_MEMORY_MIB),
            boot: Some(BootConfig {
                kernel,
                cmdline: Some("console=ttyS0 reboot=k panic=-1".into()),
                initrd: None,
            }),
            ..Default::default()
        };
        let spec = MachineSpec::from_draft(&draft, &host).unwrap();
        let console = CaptureConsole::default();
        let machine =
            machine::build_pvh_machine(&ctx, &host, &spec, Box::new(console.clone())).unwrap();
        let signal = KickSignal::install().unwrap();

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        let start = Instant::now();
        let facts = rt.block_on(async {
            let (machine, spawned) = RunningMachine::start(machine, signal);
            let mut shell = Shell {
                id: String::new(),
                version: String::new(),
                kvm_ctx: ctx,
                update_logger: |_| Ok(()),
                machine: Some(machine),
                console: None,
            };
            let (signals_tx, signals) = watch::channel(BTreeSet::new());
            let mut sources = Sources {
                requests: None,
                signals: Some(signals),
            };
            let started = shell.execute(Running::start(start, spawned));
            let ControlFlow::Continue(vmm) = started else {
                panic!("the machine did not start: {started:?}");
            };
            if let Some(signal) = pre_stop {
                signals_tx.send(BTreeSet::from([signal])).unwrap();
            }
            tokio::time::timeout(
                Duration::from_secs(30),
                drive(vmm, &mut shell, &mut sources),
            )
            .await
            .expect("machine did not converge within 30s")
        });
        Some((facts, console.contents(), start.elapsed()))
    }

    #[test]
    fn guest_reboot_converges_to_all_exited() {
        let Some((facts, output, elapsed)) = run_kernel(1, None) else {
            return;
        };
        let console = String::from_utf8_lossy(&output);
        let panic_line = console
            .lines()
            .find(|line| line.contains("Kernel panic"))
            .unwrap_or("<no panic line>");
        eprintln!(
            "guest reboot converged in {elapsed:?}: facts={facts:?}, panic_line={panic_line}"
        );

        assert!(
            facts.faults.is_empty(),
            "unexpected faults: {:?}\nconsole:\n{console}",
            facts.faults
        );
        assert_eq!(
            facts.guest_events,
            BTreeSet::from([GuestExitEvent::Reset]),
            "unexpected guest events: {:?}\nconsole:\n{console}",
            facts.guest_events
        );
        assert!(facts.host_triggers.is_empty());
        assert_eq!(lifecycle::derive_exit_code(&facts), 0);
        assert!(console.contains("Linux version"), "console:\n{console}");
        assert!(console.contains("Kernel panic"), "console:\n{console}");
    }

    #[test]
    fn smp_guest_reboot_converges_to_all_exited() {
        let Some((facts, output, elapsed)) = run_kernel(4, None) else {
            return;
        };
        let console = String::from_utf8_lossy(&output);
        let smp_line = console
            .lines()
            .find(|line| line.contains("smp: Brought up"))
            .unwrap_or("<no smp line>");
        let panic_line = console
            .lines()
            .find(|line| line.contains("Kernel panic"))
            .unwrap_or("<no panic line>");
        eprintln!(
            "4-vCPU guest reboot converged in {elapsed:?}: facts={facts:?}, smp_line={smp_line}, panic_line={panic_line}"
        );

        assert!(
            console.contains("smp: Brought up 1 node, 4 CPUs"),
            "missing 4-CPU bring-up line\nconsole:\n{console}"
        );
        assert!(
            facts.faults.is_empty(),
            "unexpected faults: {:?}\nconsole:\n{console}",
            facts.faults
        );
        assert_eq!(
            facts.guest_events,
            BTreeSet::from([GuestExitEvent::Reset]),
            "unexpected guest events: {:?}\nconsole:\n{console}",
            facts.guest_events
        );
        assert!(facts.host_triggers.is_empty());
        assert_eq!(lifecycle::derive_exit_code(&facts), 0);
    }

    #[test]
    fn host_shutdown_converges_to_all_exited() {
        let Some((facts, _, _)) = run_kernel(1, Some(HostSignal::Term)) else {
            return;
        };
        assert_eq!(
            facts.host_triggers,
            BTreeSet::from([HostStopTrigger::Signal(HostSignal::Term)])
        );
        assert!(facts.faults.is_empty());
        assert_eq!(lifecycle::derive_exit_code(&facts), 0);
    }
}

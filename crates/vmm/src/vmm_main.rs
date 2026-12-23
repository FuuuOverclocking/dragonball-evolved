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
use std::{future, mem};

use api::instance_info::{InstanceInfo, VmState};
use api::snapshot::SaveSnapshot;
use api::{ApiError, ApiErrorKind, ApiResult, ReplyToken, VmmRequest};
use logger::{error_unlimited, info_unlimited, warn_unlimited};
use tokio::sync::{mpsc, watch};
use tokio::time;
use virtio::ConsoleBackend;

use crate::ProcessContext;
use crate::console::ConsoleThread;
use crate::endpoint::{self, RawTerminal};
use crate::host::HostCapabilities;
use crate::job::{self, Job, Outcome, Work};
use crate::kvm::{KickSignal, KvmContext};
use crate::lifecycle::{
    Effect, ExitFacts, HostSignal, Input, MachineInput, Next, Spawned, Step, Vmm, VmmExit,
};
use crate::machine::{
    self, Consoles, DeviceSpec, Endpoint, Machine, MachineSpec, MachineSpecDraft, RunningMachine,
};
use crate::pause_waiters::PauseWaiters;
use crate::process_ctx::UpdateLoggerFn;
use crate::snapshot::{LoadError, Loaded};
use crate::vcpu::RunTarget;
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
    /// past configuring.
    machine: Option<RunningMachine>,
    /// The state [`Self::observe`] saw last.
    state: VmState,
    pause_waiters: PauseWaiters,
    /// `Some` while the VMM is importing or saving.
    job: Option<Job>,
    console_output: ConsoleOutput,
}

/// What is left of the consoles of the launched machine once it is gone.
#[derive(Default)]
struct ConsoleOutput {
    /// Write out what the guest printed.
    threads: Vec<ConsoleThread>,
    /// Restores the terminal when dropped.
    terminal: Option<RawTerminal>,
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
        state: VmState::default(),
        pause_waiters: PauseWaiters::default(),
        job: None,
        console_output: ConsoleOutput::default(),
    };
    let facts = drive(Vmm::default(), &mut shell, &mut sources).await;
    debug_assert!(
        shell.job.is_none(),
        "whatever stops the VM abandons the job"
    );

    wind_down(sources.requests, shell.pause_waiters, shell.console_output).await;

    let exit = VmmExit::new(facts);
    if exit.code() == 0 {
        info_unlimited!("VMM exiting with {exit:?}");
    } else {
        error_unlimited!("VMM exiting with {exit:?}");
    }
    exit
}

/// Answers the requests still waiting or queued, then gives the `console` threads time to write out
/// the guest's last output.
async fn wind_down(
    requests: Option<mpsc::Receiver<VmmRequest>>,
    mut pause_waiters: PauseWaiters,
    console_output: ConsoleOutput,
) {
    pause_waiters.preempt();
    if let Some(mut requests) = requests {
        requests.close();
        while let Some(request) = requests.recv().await {
            request.reject(ApiError::new(ApiErrorKind::ShuttingDown, "VMM is exiting"));
        }
    }
    let ConsoleOutput { threads, terminal } = console_output;
    let deadline = Instant::now() + CONSOLE_DRAIN_TIMEOUT;
    for thread in threads {
        if !thread.wait(deadline.saturating_duration_since(Instant::now())) {
            warn_unlimited!("Nobody reads a guest console; its last output is lost");
        }
    }
    drop(terminal);
}

/// Feeds inputs to `vmm` until it decides to exit.
async fn drive(mut vmm: Vmm, shell: &mut Shell, sources: &mut Sources) -> ExitFacts {
    loop {
        // Every transition leads back here before the next input, except the one that exits, after
        // which `wind_down` answers.
        shell.observe(&vmm);
        let input = tokio::select! {
            biased;
            input = next_request(&mut sources.requests) => input,
            input = next_signals(&mut sources.signals) => input,
            input = next_machine_input(&mut shell.machine) => Input::Machine(input),
            (reply, outcome) = job::ended(&mut shell.job) => shell.take_outcome(reply, outcome),
            () = sleep_until(vmm.deadline()) => Input::Deadline,
            () = sleep_until(shell.pause_waiters.deadline()) => continue,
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
    /// Does what follows from the current state alone, however the VMM got there.
    fn observe(&mut self, vmm: &Vmm) {
        let state = vmm.vm_state();
        if state != self.state {
            let from = &self.state;
            match vmm {
                Vmm::Stopping(stopping) => {
                    info_unlimited!("VM state: {from:?} -> {state:?}, {:?}", stopping.facts());
                }
                _ => info_unlimited!("VM state: {from:?} -> {state:?}"),
            }
            self.state = state;
        }
        self.pause_waiters.settle(Instant::now(), vmm);
    }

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
                        .inspect_err(|error| warn_unlimited!("The VM was not built: {error}"));
                    launch.finish(Instant::now(), built)
                }
            };
        }
    }

    fn apply(&mut self, effect: Effect) {
        match effect {
            Effect::Reply(reply, result) => reply.send(result),
            Effect::AwaitPause(reply) => self.pause_waiters.add(Instant::now(), reply),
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
            Effect::PressPowerButton(reply) => {
                let result = self.machine().press_power_button();
                if result.is_ok() {
                    info_unlimited!("The power button was pressed");
                }
                reply.send(result.map_err(|error| {
                    let message = format_args!("press the power button: {error}");
                    ApiError::new(ApiErrorKind::Internal, message)
                }));
            }
            Effect::ParkAll(epoch) => self.machine().set_target(RunTarget::Park(epoch)),
            Effect::FreezeClock => self.machine().freeze_clock(),
            Effect::RunAll => self.machine().run_all(),
            Effect::StartSave(SaveSnapshot { dir }, reply) => {
                let work = match self.machine().begin_capture() {
                    Ok(()) => Work::Capture(dir),
                    Err(error) => Work::save(dir, Err(error)),
                };
                self.job = Some(Job { reply, work });
            }
            Effect::StartRestore(config, reply) => {
                let work = Work::load(config);
                self.job = Some(Job { reply, work });
            }
            Effect::WriteSnapshot => self.write_snapshot(),
            Effect::AbandonJob => {
                if let Some(job) = self.job.take() {
                    job.abandon();
                }
            }
            Effect::ExitAll => self.machine().set_target(RunTarget::Exit),
            Effect::CompleteSlowExit(reply) => reply.send(),
            Effect::Teardown(proof) => self
                .machine
                .take()
                .expect("only a launched machine is torn down, once")
                .teardown(proof),
        }
    }

    /// Turns what came of a job into the input that the decision layer waits for.
    fn take_outcome(&mut self, reply: ReplyToken<ApiResult<()>>, outcome: Outcome) -> Input {
        match outcome {
            Outcome::Saved(result) => Input::Saved {
                reply,
                result: result
                    .inspect_err(|error| warn_unlimited!("Failed to save the VM: {error}"))
                    .map_err(ApiError::from),
            },
            Outcome::Loaded(loaded) => Input::Restored {
                reply,
                built: self
                    .restore(loaded)
                    .inspect_err(|error| warn_unlimited!("Failed to restore the VM: {error}")),
            },
        }
    }

    /// Starts to write out the machine, whose vCPUs have all reported their state.
    fn write_snapshot(&mut self) {
        let Some(job) = &mut self.job else { return };
        let Work::Capture(dir) = &mut job.work else {
            return;
        };
        let machine = self.machine.as_mut().expect("the machine is being saved");
        let snapshot = machine.finish_capture(&self.kvm_ctx);
        job.work = Work::save(mem::take(dir), snapshot);
    }

    fn machine(&mut self) -> &mut RunningMachine {
        self.machine
            .as_mut()
            .expect("machine effects are decided only while there is a machine")
    }

    /// Builds the machine `draft` describes and starts its threads, but does not let it run yet.
    fn launch(&mut self, draft: &MachineSpecDraft) -> ApiResult<Spawned> {
        let host = HostCapabilities::probe();
        let spec = MachineSpec::from_draft(draft, &host)?;
        if spec.devices().serial().is_none() && spec.devices().virtio_consoles().is_empty() {
            warn_unlimited!("The VM has no console, so nobody sees what it prints");
        }
        let (consoles, threads) = open_consoles(spec.devices())?;
        let machine =
            machine::build_machine(&self.kvm_ctx, &host, &spec, consoles).map_err(|error| {
                ApiError::new(error.api_kind(), format_args!("build the VM: {error}"))
            })?;
        self.start(machine, threads)
    }

    /// Builds the machine that was saved and starts its threads, but does not let it run yet.
    fn restore(&mut self, loaded: Result<Box<Loaded>, LoadError>) -> ApiResult<Spawned> {
        let loaded = loaded?;
        let (consoles, threads) = open_consoles(&loaded.machine.spec)?;
        let machine = machine::restore_machine(&self.kvm_ctx, *loaded, consoles)?;
        self.start(machine, threads)
    }

    /// Starts the threads of `machine`, which stand still for now. Those in `consoles` write out what
    /// it prints.
    fn start(&mut self, machine: Machine, consoles: Vec<ConsoleThread>) -> ApiResult<Spawned> {
        let kick =
            KickSignal::install().map_err(|error| ApiError::new(ApiErrorKind::Internal, error))?;
        info_unlimited!(
            "Built a VM with {} vCPUs and {} MiB of memory",
            machine.vcpus.len(),
            machine
                .memory
                .regions()
                .map(|(range, _)| range.len() >> 20)
                .sum::<u64>()
        );
        // Only a virtio console has input.
        let mut consoles_with_input = machine.spec.virtio_consoles().iter();
        let terminal = if consoles_with_input.any(|console| console.endpoint == Endpoint::Stdio) {
            RawTerminal::enter().unwrap_or_else(|error| {
                warn_unlimited!("Failed to set up the terminal for the guest: {error}");
                None
            })
        } else {
            None
        };
        let (machine, spawned) = RunningMachine::start(machine, kick);
        self.machine = Some(machine);
        self.console_output = ConsoleOutput {
            threads: consoles,
            terminal,
        };
        Ok(spawned)
    }
}

/// Opens the host side of the character devices `spec` describes. Also returns the threads that
/// write out what they print.
fn open_consoles(spec: &DeviceSpec) -> ApiResult<(Consoles, Vec<ConsoleThread>)> {
    let open = |endpoint: &Endpoint| {
        endpoint::open(endpoint).map_err(|error| {
            let message = format_args!("open the console endpoint {endpoint:?}: {error}");
            ApiError::new(ApiErrorKind::InvalidArgument, message)
        })
    };
    let mut consoles = Consoles::default();
    let mut threads = Vec::new();
    if let Some(endpoint) = spec.serial() {
        let streams = open(endpoint)?;
        consoles.serial = Some(streams.output);
        threads.extend(streams.thread);
    }
    for console in spec.virtio_consoles() {
        let streams = open(&console.endpoint)?;
        let console = ConsoleBackend::new(streams.input, streams.output);
        consoles.virtio.push(console);
        threads.extend(streams.thread);
    }
    Ok((consoles, threads))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::ops::ControlFlow;
    use std::time::{Duration, Instant};
    use std::{env, fs, process};

    use api::ApiErrorKind;
    use api::boot::BootConfig;
    use api::disk::DiskConfig;
    use api::instance_info::VmState;
    use tokio::sync::watch;
    use tokio::time;

    use super::{ConsoleOutput, Shell, Sources, drive, wind_down};
    use crate::arch::x86_64::pvh;
    use crate::devices::serial::testing::CaptureConsole;
    use crate::host::HostCapabilities;
    use crate::kvm::{KickSignal, KvmContext};
    use crate::lifecycle::{self, ExitFacts, GuestExitEvent, HostSignal, HostStopTrigger, testing};
    use crate::machine::{self, Consoles, MachineSpec, MachineSpecDraft, RunningMachine};
    use crate::pause_waiters::{PAUSE_TIMEOUT, PauseWaiters};
    use crate::root_disk;

    const GUEST_MEMORY_MIB: u32 = 256;

    /// Boots the guest kernel without a disk, which ends in a panic and a reboot.
    fn run_kernel(
        cpus: u32,
        pre_stop: Option<HostSignal>,
    ) -> Option<(ExitFacts, Vec<u8>, Duration)> {
        let spec = spec(cpus, "", vec![])?;
        Some(run_machine(&spec, pre_stop))
    }

    /// Describes a machine with the guest kernel, if there is one. `params` are for the kernel.
    fn spec(cpus: u32, params: &str, disks: Vec<DiskConfig>) -> Option<MachineSpec> {
        let draft = MachineSpecDraft {
            cpus: Some(cpus),
            memory_mib: Some(GUEST_MEMORY_MIB),
            boot: Some(BootConfig {
                kernel: pvh::tests::guest_kernel()?,
                cmdline: Some(format!("console=ttyS0 reboot=k panic=-1 {params}")),
                initrd: None,
            }),
            disks,
            ..Default::default()
        };
        let host = HostCapabilities::probe();
        Some(MachineSpec::from_draft(&draft, &host).unwrap())
    }

    /// Builds the machine and drives it to exit through the real loop. Returns why it exited, its
    /// console output and how long it ran.
    fn run_machine(
        spec: &MachineSpec,
        pre_stop: Option<HostSignal>,
    ) -> (ExitFacts, Vec<u8>, Duration) {
        let ctx = KvmContext::from_dev_path("/dev/kvm").unwrap();
        let host = HostCapabilities::probe();
        let console = CaptureConsole::default();
        let consoles = Consoles {
            serial: Some(Box::new(console.clone())),
            virtio: vec![],
        };
        let machine = machine::build_machine(&ctx, &host, spec, consoles).unwrap();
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
                state: VmState::default(),
                pause_waiters: PauseWaiters::default(),
                job: None,
                console_output: ConsoleOutput::default(),
            };
            let (signals_tx, signals) = watch::channel(BTreeSet::new());
            let mut sources = Sources {
                requests: None,
                signals: Some(signals),
            };
            let started = shell.execute(spawned.into_live().unwrap().run());
            let ControlFlow::Continue(vmm) = started else {
                panic!("the machine did not start: {started:?}");
            };
            if let Some(signal) = pre_stop {
                signals_tx.send(BTreeSet::from([signal])).unwrap();
            }
            time::timeout(
                Duration::from_secs(30),
                drive(vmm, &mut shell, &mut sources),
            )
            .await
            .expect("machine did not converge within 30s")
        });
        (facts, console.contents(), start.elapsed())
    }

    /// With a vCPU that never parks, only the time limit gets the client an answer.
    #[tokio::test]
    async fn a_pause_that_takes_too_long_wakes_the_loop() {
        let mut shell = Shell {
            id: String::new(),
            version: String::new(),
            kvm_ctx: KvmContext::from_dev_path("/dev/kvm").unwrap(),
            update_logger: |_| Ok(()),
            machine: None,
            state: VmState::default(),
            pause_waiters: PauseWaiters::default(),
            job: None,
            console_output: ConsoleOutput::default(),
        };
        let mut sources = Sources {
            requests: None,
            signals: None,
        };
        let (sender, receiver) = oneshot::channel();
        let nearly_due = Instant::now() - PAUSE_TIMEOUT + Duration::from_millis(50);
        shell.pause_waiters.add(nearly_due, sender.into());

        let answer = tokio::select! {
            answer = receiver => answer.unwrap(),
            _ = drive(testing::pausing(1), &mut shell, &mut sources) => panic!("the VMM exited"),
            () = time::sleep(Duration::from_secs(5)) => panic!("nobody answered"),
        };
        assert_eq!(answer.unwrap_err().kind(), ApiErrorKind::TimedOut);
    }

    /// The last vCPU exiting on its own ends the VMM at once, even in the middle of a pause.
    #[tokio::test]
    async fn an_exiting_vmm_answers_whoever_waits_for_a_pause() {
        let mut pause_waiters = PauseWaiters::default();
        let (sender, receiver) = oneshot::channel();
        pause_waiters.add(Instant::now(), sender.into());
        wind_down(None, pause_waiters, ConsoleOutput::default()).await;
        let answer = receiver.try_recv().unwrap();
        assert_eq!(answer.unwrap_err().kind(), ApiErrorKind::ShuttingDown);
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

    #[test]
    fn disks_behind_ports_work_and_can_be_removed_and_found_again() {
        const SECOND: &str = "this is the second disk";

        let dir = env::temp_dir().join(format!("dbe-ports-{}", process::id()));
        fs::create_dir_all(&dir).unwrap();
        let content = root_disk::pattern(1 << 20);
        let root = root_disk::create(&dir, &content, &["rescan"]);
        let second = dir.join("second");
        let mut text = format!("{SECOND}\n").into_bytes();
        text.resize(1 << 20, 0);
        fs::write(&second, text).unwrap();
        let disk = |id: &str, path, read_only| DiskConfig {
            id: id.into(),
            path,
            read_only,
        };
        let disks = vec![disk("root", root, false), disk("second", second, true)];
        let Some(spec) = spec(2, "root=/dev/vda rw quiet", disks) else {
            return;
        };
        let (facts, output, _) = run_machine(&spec.with_disks_behind_ports(), None);
        fs::remove_dir_all(&dir).unwrap();

        let console = String::from_utf8_lossy(&output);
        for when in [
            "at boot",
            "after its function was removed",
            "after its port was removed",
        ] {
            let line = format!("init: second disk {when}: {SECOND}");
            assert!(console.contains(&line), "missing {line:?}:\n{console}");
        }
        let line = format!("init: read {0}, wrote {0}, fsync 0", content.len());
        assert!(console.contains(&line), "missing {line:?}:\n{console}");
        assert_eq!(facts.guest_events, BTreeSet::from([GuestExitEvent::Reset]));
        assert!(facts.faults.is_empty(), "{:?}", facts.faults);
    }
}

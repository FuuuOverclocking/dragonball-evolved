//! A running machine driven by `vmm-main`, one event at a time, until all executors exit.

use std::collections::BTreeMap;
use std::mem::ManuallyDrop;
use std::thread::JoinHandle;
use std::time::Duration;

use memory::HostMemory;
use primitive::VcpuId;
use tokio::sync::mpsc;
use tokio::time::{self, Instant};

use crate::devices::serial::SerialPort;
use crate::kvm::{KickSignal, KvmVm, VcpuKicker};
use crate::lifecycle::{
    Action, AllExited, Event, Executor, ExitFacts, FaultFact, Finished, Phase, Running, Step,
    StopCause,
};
use crate::machine::{Machine, dispatch};
use crate::vcpu::{REPORTS_PER_VCPU, RunTargetWriter, VcpuReport};
use crate::{lifecycle, vcpu};

struct VcpuHandle {
    writer: RunTargetWriter,
    kicker: Option<VcpuKicker>,
    join: Option<JoinHandle<()>>,
}

/// Event observed by a [`RunningMachine`], returned by [`RunningMachine::next_event`].
pub(crate) enum MachineEvent {
    Report(VcpuReport),
    ReportsClosed,
    StoppingDeadline,
}

/// Outcome of feeding an event or stop cause to a [`RunningMachine`].
#[allow(
    clippy::large_enum_variant,
    reason = "short-lived and moved once per control-plane event"
)]
pub(crate) enum Progress {
    Running(RunningMachine),
    /// Every executor exited or stopping timed out; the machine has been torn down.
    Exited(ExitFacts),
}

/// A machine whose vCPU threads are spawned, tracked by the pure stopping decision layer.
///
/// Field declaration order encodes drop order. [`HostMemory`] is never dropped implicitly: only
/// teardown with an [`AllExited`] proof unmaps it, and dropping a machine any other way (such as
/// unwinding) leaves guest RAM mapped for process exit to reclaim.
pub(crate) struct RunningMachine {
    phase: Phase,
    deadline: Option<Instant>,
    stopping_timeout: Duration,
    handles: BTreeMap<VcpuId, VcpuHandle>,
    reports: mpsc::Receiver<VcpuReport>,
    reports_open: bool,
    serial: SerialPort,
    vm: KvmVm,
    host: ManuallyDrop<HostMemory>,
}

/// Drops and unmaps guest backing memory.
///
/// This is the only path that unmaps [`HostMemory`]; requiring an unforgeable [`AllExited`] proof
/// ensures every tracked executor thread has exited before guest HVAs are unmapped.
fn release_host_memory(host: HostMemory, _proof: AllExited) {
    drop(host);
}

impl RunningMachine {
    /// Spawns one thread per vCPU of `machine` and starts tracking them.
    pub(crate) fn start(
        machine: Machine,
        signal: KickSignal,
        stopping_timeout: Duration,
    ) -> Progress {
        let Machine {
            vcpus,
            serial,
            vm,
            host,
        } = machine;
        let host = ManuallyDrop::new(host);

        let report_cap = (REPORTS_PER_VCPU * vcpus.len()).max(1);
        let (report_tx, reports) = mpsc::channel(report_cap);

        let mut handles = BTreeMap::new();
        let mut spawn_faults = Vec::new();
        for vcpu in vcpus {
            let id = vcpu.id();
            let (writer, reader) = vcpu::run_target_slot();
            match vcpu::spawn_vcpu(vcpu, signal, reader, report_tx.clone()) {
                Ok(join) => {
                    let handle = VcpuHandle {
                        writer,
                        kicker: None,
                        join: Some(join),
                    };
                    handles.insert(id, handle);
                }
                Err(_) => {
                    spawn_faults.push(StopCause::Fault(FaultFact::VcpuSpawnFailed { vcpu: id }));
                }
            }
        }
        drop(report_tx);

        let executors = handles.keys().map(|&id| Executor::Vcpu(id)).collect();
        let mut progress = Progress::Running(Self {
            phase: Phase::Running(Running::new(executors)),
            deadline: None,
            stopping_timeout,
            handles,
            reports,
            reports_open: true,
            serial,
            vm,
            host,
        });
        for fault in spawn_faults {
            progress = match progress {
                Progress::Running(machine) => machine.stop(fault),
                exited @ Progress::Exited(_) => exited,
            };
        }
        progress
    }

    /// Returns whether the machine has started stopping; it never runs again once it has.
    pub(crate) fn is_stopping(&self) -> bool {
        matches!(self.phase, Phase::Stopping(_))
    }

    /// Waits for the next event. Cancel-safe: dropping the future loses no event.
    pub(crate) async fn next_event(&mut self) -> MachineEvent {
        let deadline = self.deadline;
        tokio::select! {
            report = self.reports.recv(), if self.reports_open => match report {
                Some(report) => MachineEvent::Report(report),
                None => MachineEvent::ReportsClosed,
            },
            _ = async {
                if let Some(at) = deadline {
                    time::sleep_until(at).await;
                }
            }, if deadline.is_some() => MachineEvent::StoppingDeadline,
            else => std::future::pending().await,
        }
    }

    /// Stops the machine for `cause`; causes after the first are only recorded.
    pub(crate) fn stop(self, cause: StopCause) -> Progress {
        self.advance(Event::Stop(cause))
    }

    pub(crate) fn on_event(mut self, event: MachineEvent) -> Progress {
        match event {
            MachineEvent::Report(report) => self.on_report(report),
            MachineEvent::ReportsClosed => {
                // A closed report channel cannot occur before the last `Exited` report when vCPUs
                // were spawned because each thread's drop guard sends `Exited` before dropping its
                // sender clone. Fall back defensively if it ever does.
                self.reports_open = false;
                if self.is_stopping() {
                    self.advance(Event::StoppingTimeout)
                } else {
                    Progress::Running(self)
                }
            }
            MachineEvent::StoppingDeadline => {
                self.deadline = None;
                self.advance(Event::StoppingTimeout)
            }
        }
    }

    fn on_report(mut self, report: VcpuReport) -> Progress {
        match report {
            VcpuReport::Started { vcpu, kicker } => {
                if let Some(handle) = self.handles.get_mut(&vcpu) {
                    if matches!(self.phase, Phase::Stopping(_)) {
                        let _ = kicker.kick();
                    }
                    handle.kicker = Some(kicker);
                }
                Progress::Running(self)
            }
            VcpuReport::SlowExit(slow) => {
                let outcome = dispatch::handle_slow_access(&mut self.serial, &slow.access);
                // Publish `Exit` and kick every vCPU before replying, so the replying vCPU observes
                // its exit target on its next `Interrupted` exit.
                let progress = match outcome.stop {
                    Some(stop) => self.stop(stop),
                    None => Progress::Running(self),
                };
                let _ = slow.reply.send(outcome.reply);
                progress
            }
            VcpuReport::Stop { cause, .. } => self.stop(cause),
            VcpuReport::Exited { vcpu, panicked } => {
                if let Some(handle) = self.handles.get_mut(&vcpu)
                    && let Some(join) = handle.join.take()
                {
                    // Returns promptly because the thread's drop guard sends `Exited` immediately
                    // before returning from its entry point.
                    let _ = join.join();
                }
                self.advance(Event::Exited {
                    executor: Executor::Vcpu(vcpu),
                    panicked,
                })
            }
        }
    }

    fn advance(mut self, event: Event) -> Progress {
        match lifecycle::step(self.phase, event) {
            Step::Continue(next, actions) => {
                self.phase = next;
                for action in actions {
                    match action {
                        Action::ExitAll => {
                            for handle in self.handles.values() {
                                handle.writer.set_exit();
                                if let Some(kicker) = &handle.kicker {
                                    let _ = kicker.kick();
                                }
                            }
                        }
                        Action::ArmStoppingTimer => {
                            self.deadline = Some(Instant::now() + self.stopping_timeout);
                        }
                    }
                }
                Progress::Running(self)
            }
            Step::Finished(finished) => Progress::Exited(teardown(
                self.handles,
                self.serial,
                self.vm,
                self.host,
                finished,
            )),
        }
    }
}

fn teardown(
    handles: BTreeMap<VcpuId, VcpuHandle>,
    serial: SerialPort,
    vm: KvmVm,
    host: ManuallyDrop<HostMemory>,
    finished: Finished,
) -> ExitFacts {
    drop(handles);
    drop(serial);
    drop(vm);
    match finished {
        Finished::AllExited(facts, proof) => {
            release_host_memory(ManuallyDrop::into_inner(host), proof);
            facts
        }
        Finished::TimedOut(facts) => {
            // Stuck threads may still hold guest HVAs; skip munmap and let process exit reclaim
            // the address space atomically.
            facts
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::time::{Duration, Instant};

    use api::boot::BootConfig;

    use super::{Progress, RunningMachine};
    use crate::arch::x86_64::pvh;
    use crate::devices::serial::testing::CaptureConsole;
    use crate::host::HostCapabilities;
    use crate::kvm::{KickSignal, KvmContext};
    use crate::lifecycle::{ExitFacts, GuestExitEvent, HostStopTrigger, StopCause};
    use crate::machine::{MachineSpec, MachineSpecDraft};
    use crate::{lifecycle, machine};

    async fn run_to_exit(mut progress: Progress) -> ExitFacts {
        loop {
            match progress {
                Progress::Running(mut machine) => {
                    let event = machine.next_event().await;
                    progress = machine.on_event(event);
                }
                Progress::Exited(facts) => return facts,
            }
        }
    }

    const GUEST_MEMORY_MIB: u32 = 256;

    fn run_kernel(
        cpus: u32,
        pre_stop: Option<HostStopTrigger>,
    ) -> Option<(ExitFacts, Vec<u8>, Duration)> {
        let Some(kernel) = pvh::tests::guest_kernel() else {
            eprintln!("skipping machine::run test: no guest kernel image found");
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
            let started = RunningMachine::start(machine, signal, Duration::from_secs(10));
            let progress = match (started, pre_stop) {
                (Progress::Running(machine), Some(trigger)) => {
                    machine.stop(StopCause::Host(trigger))
                }
                (progress, _) => progress,
            };
            tokio::time::timeout(Duration::from_secs(30), run_to_exit(progress))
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
        let Some((facts, _, _)) = run_kernel(1, Some(HostStopTrigger::ShutdownVmm)) else {
            return;
        };
        assert_eq!(
            facts.host_triggers,
            BTreeSet::from([HostStopTrigger::ShutdownVmm])
        );
        assert!(facts.faults.is_empty());
        assert_eq!(lifecycle::derive_exit_code(&facts), 0);
    }
}

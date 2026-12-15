//! Single-threaded `vmm-main` async event loop driving vCPU executors to clean teardown.

use std::collections::{BTreeMap, BTreeSet};
use std::thread::JoinHandle;
use std::time::Duration;

use memory::HostMemory;
use primitive::VcpuId;
use tokio::sync::mpsc;
use tokio::time::{Instant, sleep_until};

use crate::kvm::{KickSignal, VcpuKicker};
use crate::lifecycle::{
    Action, AllExited, Event, Executor, ExitFacts, FaultFact, Finished, HostStopTrigger, Phase,
    Running, Step, StopCause, step,
};
use crate::machine::{Machine, handle_slow_access};
use crate::vcpu::{REPORTS_PER_VCPU, RunTargetWriter, VcpuReport, run_target_slot, spawn_vcpu};

struct VcpuHandle {
    writer: RunTargetWriter,
    kicker: Option<VcpuKicker>,
    join: Option<JoinHandle<()>>,
}

/// Drops and unmaps guest backing memory.
///
/// This is the only path that unmaps [`HostMemory`]; requiring an unforgeable [`AllExited`] proof
/// ensures every tracked executor thread has exited before guest HVAs are unmapped.
fn release_host_memory(host: HostMemory, _proof: AllExited) {
    drop(host);
}

fn advance(
    phase: &mut Option<Phase>,
    event: Event,
    handles: &mut BTreeMap<VcpuId, VcpuHandle>,
    deadline: &mut Option<Instant>,
    stopping_timeout: Duration,
) -> Option<Finished> {
    let current = phase.take().expect("lifecycle phase present while active");
    match step(current, event) {
        Step::Continue(next, actions) => {
            *phase = Some(next);
            for action in actions {
                match action {
                    Action::ExitAll => {
                        for handle in handles.values() {
                            handle.writer.set_exit();
                            if let Some(kicker) = &handle.kicker {
                                let _ = kicker.kick();
                            }
                        }
                    }
                    Action::ArmStoppingTimer => {
                        *deadline = Some(Instant::now() + stopping_timeout);
                    }
                }
            }
            None
        }
        Step::Finished(done) => Some(done),
    }
}

/// Runs `machine` on the single-threaded `vmm-main` event loop until all executors exit or time out.
pub(crate) async fn run_machine(
    machine: Machine,
    signal: KickSignal,
    mut host_stops: mpsc::Receiver<HostStopTrigger>,
    stopping_timeout: Duration,
) -> ExitFacts {
    // Bind `host` first so unwinding drops `vcpus` -> `serial` -> `vm` -> `host`.
    let Machine {
        host,
        vm,
        mut serial,
        vcpus,
    } = machine;

    let report_cap = (REPORTS_PER_VCPU * vcpus.len()).max(1);
    let (report_tx, mut report_rx) = mpsc::channel(report_cap);

    let mut handles = BTreeMap::new();
    let mut spawned = BTreeSet::new();
    let mut spawn_faults = Vec::new();

    for vcpu in vcpus {
        let id = vcpu.id();
        let (writer, reader) = run_target_slot();
        match spawn_vcpu(vcpu, signal, reader, report_tx.clone()) {
            Ok(join) => {
                spawned.insert(Executor::Vcpu(id));
                handles.insert(
                    id,
                    VcpuHandle {
                        writer,
                        kicker: None,
                        join: Some(join),
                    },
                );
            }
            Err(_) => {
                spawn_faults.push(StopCause::Fault(FaultFact::VcpuSpawnFailed { vcpu: id }));
            }
        }
    }
    drop(report_tx);

    let mut phase = Some(Phase::Running(Running::new(spawned)));
    let mut deadline: Option<Instant> = None;
    let mut finished = None;

    for fault in spawn_faults {
        finished = advance(
            &mut phase,
            Event::Stop(fault),
            &mut handles,
            &mut deadline,
            stopping_timeout,
        );
        if finished.is_some() {
            break;
        }
    }

    let mut reports_open = true;
    let mut host_open = true;

    while finished.is_none() {
        tokio::select! {
            report = report_rx.recv(), if reports_open => {
                match report {
                    Some(VcpuReport::Started { vcpu, kicker }) => {
                        if let Some(handle) = handles.get_mut(&vcpu) {
                            if matches!(phase, Some(Phase::Stopping(_))) {
                                let _ = kicker.kick();
                            }
                            handle.kicker = Some(kicker);
                        }
                    }
                    Some(VcpuReport::SlowExit(slow)) => {
                        let outcome = handle_slow_access(&mut serial, &slow.access);
                        if let Some(stop) = outcome.stop {
                            finished = advance(
                                &mut phase,
                                Event::Stop(stop),
                                &mut handles,
                                &mut deadline,
                                stopping_timeout,
                            );
                        }
                        let _ = slow.reply.send(outcome.reply);
                    }
                    Some(VcpuReport::Stop { cause, .. }) => {
                        finished = advance(
                            &mut phase,
                            Event::Stop(cause),
                            &mut handles,
                            &mut deadline,
                            stopping_timeout,
                        );
                    }
                    Some(VcpuReport::Exited { vcpu, panicked }) => {
                        if let Some(handle) = handles.get_mut(&vcpu)
                            && let Some(join) = handle.join.take()
                        {
                            // Returns promptly because the thread's drop guard sends `Exited`
                            // immediately before returning from its entry point.
                            let _ = join.join();
                        }
                        finished = advance(
                            &mut phase,
                            Event::Exited {
                                executor: Executor::Vcpu(vcpu),
                                panicked,
                            },
                            &mut handles,
                            &mut deadline,
                            stopping_timeout,
                        );
                    }
                    None => {
                        // A closed report channel cannot occur before the last `Exited` report
                        // when vCPUs were spawned because each thread's drop guard sends `Exited`
                        // before dropping its sender clone. Fall back defensively if it ever does.
                        reports_open = false;
                        if matches!(phase, Some(Phase::Stopping(_))) {
                            finished = advance(
                                &mut phase,
                                Event::StoppingTimeout,
                                &mut handles,
                                &mut deadline,
                                stopping_timeout,
                            );
                        }
                    }
                }
            }
            trigger = host_stops.recv(), if host_open => {
                match trigger {
                    Some(trigger) => {
                        finished = advance(
                            &mut phase,
                            Event::Stop(StopCause::Host(trigger)),
                            &mut handles,
                            &mut deadline,
                            stopping_timeout,
                        );
                    }
                    None => host_open = false,
                }
            }
            _ = async {
                if let Some(at) = deadline {
                    sleep_until(at).await;
                }
            }, if deadline.is_some() => {
                deadline = None;
                finished = advance(
                    &mut phase,
                    Event::StoppingTimeout,
                    &mut handles,
                    &mut deadline,
                    stopping_timeout,
                );
            }
        }
    }

    drop(handles);
    drop(serial);
    match finished.expect("loop exits only when Finished") {
        Finished::AllExited(facts, proof) => {
            drop(vm);
            release_host_memory(host, proof);
            facts
        }
        Finished::TimedOut(facts) => {
            drop(vm);
            // Stuck threads may still hold guest HVAs; skip munmap and let process exit reclaim
            // the address space atomically.
            std::mem::forget(host);
            facts
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::num::NonZeroU8;
    use std::time::{Duration, Instant};

    use tokio::sync::mpsc;

    use super::run_machine;
    use crate::arch::x86_64::pvh::tests::guest_kernel;
    use crate::devices::serial::testing::CaptureConsole;
    use crate::kvm::{KickSignal, KvmContext};
    use crate::lifecycle::{ExitFacts, GuestExitEvent, HostStopTrigger, derive_exit_code};
    use crate::machine::{MachineConfig, build_pvh_machine};

    const MIB: u64 = 1 << 20;
    const GUEST_RAM_SIZE: u64 = 256 * MIB;

    fn run_kernel(
        vcpu_count: NonZeroU8,
        pre_stop: Option<HostStopTrigger>,
    ) -> Option<(ExitFacts, Vec<u8>, Duration)> {
        let Some(kernel) = guest_kernel() else {
            eprintln!("skipping machine::run test: no guest kernel image found");
            return None;
        };

        let ctx = KvmContext::from_dev_path("/dev/kvm").unwrap();
        let config = MachineConfig {
            vcpu_count,
            mem_size: GUEST_RAM_SIZE,
            kernel: &kernel,
            cmdline: "console=ttyS0 reboot=k panic=-1",
        };
        let console = CaptureConsole::default();
        let machine = build_pvh_machine(&ctx, &config, Box::new(console.clone())).unwrap();
        let signal = KickSignal::install().unwrap();
        let (tx, rx) = mpsc::channel(4);
        if let Some(trigger) = pre_stop {
            tx.try_send(trigger).unwrap();
        }

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        let start = Instant::now();
        let facts = rt.block_on(async {
            tokio::time::timeout(
                Duration::from_secs(30),
                run_machine(machine, signal, rx, Duration::from_secs(10)),
            )
            .await
            .expect("machine did not converge within 30s")
        });
        drop(tx);
        Some((facts, console.contents(), start.elapsed()))
    }

    #[test]
    fn guest_reboot_converges_to_all_exited() {
        let Some((facts, output, elapsed)) = run_kernel(NonZeroU8::MIN, None) else {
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
        assert_eq!(derive_exit_code(&facts), 0);
        assert!(console.contains("Linux version"), "console:\n{console}");
        assert!(console.contains("Kernel panic"), "console:\n{console}");
    }

    #[test]
    fn smp_guest_reboot_converges_to_all_exited() {
        let Some((facts, output, elapsed)) = run_kernel(NonZeroU8::new(4).unwrap(), None) else {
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
        assert_eq!(derive_exit_code(&facts), 0);
    }

    #[test]
    fn host_shutdown_converges_to_all_exited() {
        let Some((facts, _, _)) = run_kernel(NonZeroU8::MIN, Some(HostStopTrigger::ShutdownVmm))
        else {
            return;
        };
        assert_eq!(
            facts.host_triggers,
            BTreeSet::from([HostStopTrigger::ShutdownVmm])
        );
        assert!(facts.faults.is_empty());
        assert_eq!(derive_exit_code(&facts), 0);
    }
}

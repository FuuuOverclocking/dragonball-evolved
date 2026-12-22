//! Resources of a launched machine: its vCPU threads, devices, KVM VM and guest memory.
//!
//! [`RunningMachine`] decides nothing. It does the shell's part of what the machine reports, and
//! executes what the decision layer (`crate::lifecycle`) asks for.

use std::collections::BTreeMap;
use std::future;
use std::mem::ManuallyDrop;
use std::thread::JoinHandle;
use std::time::Instant;

use logger::info_unlimited;
use memory::HostMemory;
use primitive::VcpuId;
use tokio::sync::mpsc;

use crate::devices::Devices;
use crate::kvm::{KickSignal, KvmVm, VcpuKicker};
use crate::lifecycle::{AllExited, Executor, FaultFact, MachineInput, Spawned, StopCause};
use crate::machine::slow_exit_stats::SlowExitStats;
use crate::machine::{Machine, dispatch};
use crate::vcpu::{self, REPORTS_PER_VCPU, RunTarget, RunTargetWriter, SlowReply, VcpuReport};

struct VcpuHandle {
    writer: RunTargetWriter,
    /// `None` until the vCPU thread reports that it started.
    kicker: Option<VcpuKicker>,
    /// `None` once the thread has been joined.
    join: Option<JoinHandle<()>>,
}

impl VcpuHandle {
    /// Publishes `target`, and gets the vCPU out of the guest to look at it.
    fn set_target(&self, target: RunTarget) {
        self.writer.set(target);
        self.interrupt();
    }

    /// Records the kicker of a vCPU that just started. Its target may have changed before there was
    /// a way to kick it, and it only looks at its target when interrupted.
    fn started(&mut self, kicker: VcpuKicker) {
        self.kicker = Some(kicker);
        self.interrupt();
    }

    /// Kicks the vCPU, if it has started, unless its target is to run.
    fn interrupt(&self) {
        if let Some(kicker) = &self.kicker
            && self.writer.get() != RunTarget::Run
        {
            // False only if the thread is gone, and then there is nothing to interrupt.
            let _ = kicker.kick();
        }
    }
}

/// A machine whose vCPU threads are spawned.
///
/// Field declaration order encodes drop order. [`HostMemory`] is never dropped implicitly: only
/// teardown with an [`AllExited`] proof unmaps it, and dropping a machine any other way (such as
/// unwinding) leaves guest RAM mapped for process exit to reclaim.
pub(crate) struct RunningMachine {
    vcpu_handles: BTreeMap<VcpuId, VcpuHandle>,
    /// `None` once every vCPU thread has dropped its sender.
    vcpu_reports: Option<mpsc::Receiver<VcpuReport>>,
    slow_exits: SlowExitStats,
    devices: Devices,
    vm: KvmVm,
    host_mem: ManuallyDrop<HostMemory>,
}

/// Drops and unmaps guest backing memory.
///
/// This is the only path that unmaps [`HostMemory`]; requiring an unforgeable [`AllExited`] proof
/// ensures every tracked executor thread has exited before guest HVAs are unmapped.
fn release_host_memory(host_mem: HostMemory, _proof: AllExited) {
    drop(host_mem);
}

impl RunningMachine {
    /// Spawns one thread per vCPU of `machine`.
    pub(crate) fn start(machine: Machine, signal: KickSignal) -> (Self, Spawned) {
        let Machine {
            vcpus,
            devices,
            vm,
            host_mem,
        } = machine;
        let host_mem = ManuallyDrop::new(host_mem);

        let report_cap = (REPORTS_PER_VCPU * vcpus.len()).max(1);
        let (report_tx, vcpu_reports) = mpsc::channel(report_cap);

        let mut vcpu_handles = BTreeMap::new();
        let mut spawned = Spawned::default();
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
                    vcpu_handles.insert(id, handle);
                    spawned.executors.insert(Executor::Vcpu(id));
                }
                Err(_) => {
                    let fault = FaultFact::VcpuSpawnFailed { vcpu: id };
                    spawned.faults = spawned.faults.with(StopCause::Fault(fault));
                }
            }
        }

        let machine = Self {
            vcpu_handles,
            vcpu_reports: Some(vcpu_reports),
            slow_exits: SlowExitStats::default(),
            devices,
            vm,
            host_mem,
        };
        (machine, spawned)
    }

    /// Waits for the machine to report something and does the shell's part of it.
    ///
    /// Cancel-safe: it awaits only reports and handles each one at once, so dropping the future
    /// loses none.
    pub(crate) async fn next_input(&mut self) -> MachineInput {
        loop {
            let Some(reports) = &mut self.vcpu_reports else {
                return future::pending().await;
            };
            let Some(report) = reports.recv().await else {
                self.vcpu_reports = None;
                return MachineInput::ReportsClosed;
            };
            if let Some(input) = self.on_report(report) {
                return input;
            }
        }
    }

    /// Returns what there is to decide about `report`, if anything.
    fn on_report(&mut self, report: VcpuReport) -> Option<MachineInput> {
        let input = match report {
            VcpuReport::Started { vcpu, kicker } => {
                if let Some(handle) = self.vcpu_handles.get_mut(&vcpu) {
                    handle.started(kicker);
                }
                return None;
            }
            VcpuReport::Parked { vcpu, epoch } => MachineInput::Parked {
                executor: Executor::Vcpu(vcpu),
                epoch,
            },
            VcpuReport::SlowExit(slow) => {
                let start = Instant::now();
                let outcome =
                    dispatch::handle_slow_access(&mut self.devices, &self.vm, &slow.access);
                self.slow_exits.handled(outcome.class, start.elapsed());
                MachineInput::SlowExit {
                    stop: outcome.stop,
                    reply: SlowReply::new(slow.reply, outcome.reply),
                }
            }
            VcpuReport::Stop { cause, .. } => MachineInput::Stop(cause),
            VcpuReport::Exited {
                vcpu,
                panicked,
                slow_exit_waits,
            } => {
                self.slow_exits.waited(slow_exit_waits);
                if let Some(handle) = self.vcpu_handles.get_mut(&vcpu)
                    && let Some(join) = handle.join.take()
                {
                    // Returns promptly because the thread's drop guard sends `Exited` immediately
                    // before returning from its entry point.
                    let _ = join.join();
                }
                MachineInput::Exited {
                    executor: Executor::Vcpu(vcpu),
                    panicked,
                }
            }
        };
        Some(input)
    }

    /// Has every vCPU follow `target`, including the ones that are still starting.
    pub(crate) fn set_target(&self, target: RunTarget) {
        for handle in self.vcpu_handles.values() {
            handle.set_target(target);
        }
    }

    /// Releases the machine, unmapping guest memory only with a proof that no thread can use it.
    pub(crate) fn teardown(self, proof: Option<AllExited>) {
        let Self {
            vcpu_handles,
            vcpu_reports,
            slow_exits,
            devices,
            vm,
            host_mem,
        } = self;
        info_unlimited!("Slow exits: {slow_exits}");
        drop(vcpu_handles);
        drop(vcpu_reports);
        drop(devices);
        drop(vm);
        if let Some(proof) = proof {
            release_host_memory(ManuallyDrop::into_inner(host_mem), proof);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::io;
    use std::time::Duration;

    use api::boot::BootConfig;
    use primitive::VcpuId;
    use tokio::{runtime, time};

    use super::RunningMachine;
    use crate::arch::x86_64::pvh;
    use crate::host::HostCapabilities;
    use crate::kvm::{KickSignal, KvmContext};
    use crate::lifecycle::MachineInput;
    use crate::machine::{self, MachineSpec, MachineSpecDraft};
    use crate::vcpu::{ParkEpoch, RunTarget, VcpuReport};

    const VCPUS: u32 = 3;

    /// Waits until every vCPU has parked at `epoch`, answering slow exits meanwhile.
    async fn all_parked(machine: &mut RunningMachine, epoch: ParkEpoch) {
        let mut running: BTreeSet<_> = (0..VCPUS).map(VcpuId::new).collect();
        while !running.is_empty() {
            let report = machine.vcpu_reports.as_mut().unwrap().recv().await.unwrap();
            if let VcpuReport::Parked { vcpu, epoch: at } = &report {
                assert_eq!(*at, epoch);
                assert!(running.remove(vcpu), "{vcpu:?} parked twice");
            }
            match machine.on_report(report) {
                Some(MachineInput::SlowExit { reply, .. }) => reply.send(),
                Some(MachineInput::Parked { .. }) | None => {}
                Some(_) => panic!("the guest must not stop"),
            }
        }
    }

    /// The secondary vCPUs wait in the kernel to be started by the guest, so only a kick makes them
    /// look at their target.
    #[test]
    fn a_target_set_before_the_vcpus_report_in_reaches_them_all() {
        let Some(kernel) = pvh::tests::guest_kernel() else {
            return;
        };
        let draft = MachineSpecDraft {
            cpus: Some(VCPUS),
            memory_mib: Some(256),
            boot: Some(BootConfig {
                kernel,
                cmdline: Some("console=ttyS0 reboot=k panic=-1".into()),
                initrd: None,
            }),
            ..Default::default()
        };
        let ctx = KvmContext::from_dev_path("/dev/kvm").unwrap();
        let host = HostCapabilities::probe();
        let spec = MachineSpec::from_draft(&draft, &host).unwrap();
        let machine = machine::build_pvh_machine(&ctx, &host, &spec, Box::new(io::sink())).unwrap();
        let (mut machine, _) = RunningMachine::start(machine, KickSignal::install().unwrap());

        let scenario = async {
            let first = ParkEpoch::default().next();
            machine.set_target(RunTarget::Park(first));
            all_parked(&mut machine, first).await;

            machine.set_target(RunTarget::Run);
            let second = first.next();
            machine.set_target(RunTarget::Park(second));
            all_parked(&mut machine, second).await;

            machine.set_target(RunTarget::Exit);
            while !matches!(machine.next_input().await, MachineInput::ReportsClosed) {}
        };
        let rt = runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        rt.block_on(async { time::timeout(Duration::from_secs(10), scenario).await })
            .expect("a vCPU did not follow its target");
    }
}

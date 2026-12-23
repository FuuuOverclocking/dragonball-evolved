//! Resources of a launched machine: its vCPU and worker threads, devices, KVM VM and guest memory.
//!
//! [`RunningMachine`] decides nothing. It does the shell's part of what the machine reports, and
//! executes what the decision layer (`crate::lifecycle`) asks for.

use std::collections::{BTreeMap, VecDeque};
use std::fs::File;
use std::mem::ManuallyDrop;
use std::thread::JoinHandle;
use std::time::Instant;
use std::{future, io};

use logger::{info_unlimited, warn_unlimited};
use memory::{HostMemory, MemoryMap};
use primitive::{FunctionPath, VcpuId};
use tokio::sync::mpsc;

use crate::arch::x86_64::memory::GUEST_RAM_BACKING;
use crate::devices::Devices;
use crate::devices::power::POWER_BUTTON_GSI;
use crate::kvm::{
    FrozenClock, KickSignal, KvmContext, KvmError, KvmVm, PausedCycles, StateError, VcpuKicker,
    VcpuState,
};
use crate::lifecycle::{AllExited, Executor, FaultFact, MachineInput, Spawned, StopCause};
use crate::machine::slow_exit_stats::SlowExitStats;
use crate::machine::{DeviceSpec, Machine, dispatch};
use crate::snapshot::{CpuidTable, MachineState, SaveError, Snapshot};
use crate::vcpu::{
    self, ParkEpoch, REPORTS_PER_VCPU, RunTarget, RunTargetWriter, SlowReply, VcpuReport,
};
use crate::worker::{REPORTS_PER_WORKER, WorkerReport};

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
            && !self.writer.get().is_run()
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
    /// The threads that have not been joined.
    workers: BTreeMap<FunctionPath, JoinHandle<()>>,
    /// `None` once every worker has dropped its sender.
    worker_reports: Option<mpsc::Receiver<WorkerReport>>,
    /// What the current target led to at once, without a report.
    ready: VecDeque<MachineInput>,
    slow_exits: SlowExitStats,
    /// `Some` while the machine is paused, and before a restored one runs.
    frozen_clock: Option<FrozenClock>,
    paused_cycles: PausedCycles,
    /// What the vCPUs have reported to be saved.
    captured: BTreeMap<VcpuId, Result<VcpuState, StateError>>,
    spec: DeviceSpec,
    memory: MemoryMap,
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

/// Waits for the next report from `source`, which becomes `None` when it closes. Never returns if it
/// already is.
async fn next_report<T>(source: &mut Option<mpsc::Receiver<T>>) -> Option<T> {
    let Some(reports) = source else {
        return future::pending().await;
    };
    let report = reports.recv().await;
    if report.is_none() {
        *source = None;
    }
    report
}

impl RunningMachine {
    /// Spawns one thread per vCPU and per worker of `machine`. They stand still until
    /// [`Self::run_all`], like those of a paused machine.
    pub(crate) fn start(machine: Machine, signal: KickSignal) -> (Self, Spawned) {
        // No round of parking has this epoch, so nobody mistakes the reports for theirs.
        let target = RunTarget::Park(ParkEpoch::default());
        let Machine {
            vcpus,
            workers: unspawned,
            devices,
            vm,
            host_mem,
            memory,
            spec,
            frozen_clock,
        } = machine;
        let host_mem = ManuallyDrop::new(host_mem);

        let report_cap = (REPORTS_PER_VCPU * vcpus.len()).max(1);
        let (report_tx, vcpu_reports) = mpsc::channel(report_cap);

        let mut vcpu_handles = BTreeMap::new();
        let mut spawned = Spawned::default();
        for vcpu in vcpus {
            let id = vcpu.id();
            let (writer, reader) = vcpu::run_target_slot(target);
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
                    let fault = FaultFact::SpawnFailed(Executor::Vcpu(id));
                    spawned.faults = spawned.faults.with(StopCause::Fault(fault));
                }
            }
        }

        let report_cap = (REPORTS_PER_WORKER * unspawned.len()).max(1);
        let (report_tx, worker_reports) = mpsc::channel(report_cap);
        let mut workers = BTreeMap::new();
        for worker in unspawned {
            let device = worker.device();
            match worker.spawn(report_tx.clone()) {
                Ok(join) => {
                    workers.insert(device, join);
                    spawned.executors.insert(Executor::Worker(device));
                }
                Err(_) => {
                    let fault = FaultFact::SpawnFailed(Executor::Worker(device));
                    spawned.faults = spawned.faults.with(StopCause::Fault(fault));
                }
            }
        }

        let mut machine = Self {
            vcpu_handles,
            vcpu_reports: Some(vcpu_reports),
            workers,
            worker_reports: Some(worker_reports),
            ready: VecDeque::new(),
            slow_exits: SlowExitStats::default(),
            frozen_clock,
            paused_cycles: PausedCycles::default(),
            captured: BTreeMap::new(),
            spec,
            memory,
            devices,
            vm,
            host_mem,
        };
        machine.devices.set_target(target);
        (machine, spawned)
    }

    /// Waits for the machine to report something and does the shell's part of it.
    ///
    /// Cancel-safe: it awaits only reports and handles each one at once, so dropping the future
    /// loses none.
    pub(crate) async fn next_input(&mut self) -> MachineInput {
        loop {
            if let Some(input) = self.ready.pop_front() {
                return input;
            }
            let input = tokio::select! {
                report = next_report(&mut self.vcpu_reports) => match report {
                    Some(report) => self.on_report(report),
                    None => self.reports_closed(),
                },
                report = next_report(&mut self.worker_reports) => match report {
                    Some(report) => self.on_worker_report(report),
                    None => self.reports_closed(),
                },
            };
            if let Some(input) = input {
                return input;
            }
        }
    }

    /// Returns the input that follows from a source of reports having closed, if it was the last.
    fn reports_closed(&self) -> Option<MachineInput> {
        (self.vcpu_reports.is_none() && self.worker_reports.is_none())
            .then_some(MachineInput::ReportsClosed)
    }

    /// Returns what there is to decide about the report of a worker, if anything.
    fn on_worker_report(&mut self, report: WorkerReport) -> Option<MachineInput> {
        let device = report.device();
        let executor = Executor::Worker(device);
        let exited = match report {
            WorkerReport::Failed { .. } | WorkerReport::Returned { .. } => None,
            WorkerReport::Exited { panicked, .. } => {
                if let Some(join) = self.workers.remove(&device) {
                    // Returns promptly, like the join of a vCPU thread.
                    let _ = join.join();
                }
                Some(MachineInput::Exited { executor, panicked })
            }
        };
        let parked = self.devices.on_worker_report(report);
        exited.or_else(|| parked.map(|epoch| MachineInput::Parked { executor, epoch }))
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
            VcpuReport::Captured { vcpu, state } => {
                self.captured.insert(vcpu, *state);
                MachineInput::Captured(vcpu)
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

    /// Stops the clocks of the guest, unless they have not run yet. Every executor must have parked.
    ///
    /// If that fails, which KVM gives no reason to expect, the guest will see the pause.
    pub(crate) fn freeze_clock(&mut self) {
        if self.frozen_clock.is_some() {
            return;
        }
        match self.vm.freeze_clock() {
            Ok(frozen) => self.frozen_clock = Some(frozen),
            Err(error) => warn_unlimited!("The guest will see time jump: {error}"),
        }
    }

    /// Has every vCPU and worker run, and the clocks of the guest go on if they were stopped.
    pub(crate) fn run_all(&mut self) {
        if let Some(frozen) = self.frozen_clock.take() {
            match self.vm.thaw_clock(&frozen, self.paused_cycles) {
                Ok(paused) => self.paused_cycles = paused,
                Err(error) => warn_unlimited!("The guest sees time jump: {error}"),
            }
        }
        self.set_target(RunTarget::Run(self.paused_cycles));
    }

    /// Has the guest find out that its power button was pressed, if it listens.
    pub(crate) fn press_power_button(&self) -> Result<(), KvmError> {
        self.vm.pulse_irq(POWER_BUTTON_GSI)
    }

    /// Asks every vCPU for its state. The machine must be paused.
    pub(crate) fn begin_capture(&mut self) -> Result<(), SaveError> {
        self.captured.clear();
        let frozen = self.frozen_clock.as_ref().ok_or(SaveError::ClocksRun)?;
        let frozen = frozen.tsc(self.paused_cycles);
        // An interrupt that is still on its way is not part of any state.
        self.devices.flush_interrupts(&self.vm)?;
        for handle in self.vcpu_handles.values() {
            handle.writer.capture(frozen);
        }
        Ok(())
    }

    /// Returns everything there is to save, now that every vCPU has reported its state.
    pub(crate) fn finish_capture(&mut self, ctx: &KvmContext) -> Result<Snapshot, SaveError> {
        let captured = std::mem::take(&mut self.captured);
        let vcpus = captured.into_values().collect::<Result<Vec<_>, _>>()?;
        let frozen = self.frozen_clock.as_ref().ok_or(SaveError::ClocksRun)?;
        let spec = self.spec.clone().with_absolute_paths();
        let machine = MachineState {
            cpuid: CpuidTable::of_host(ctx, vcpus.len() as u32),
            spec: spec.map_err(SaveError::io("look up the working directory"))?,
            memory: self.memory.clone(),
            vm: self.vm.capture(frozen)?,
            vcpus,
            devices: self.devices.save()?,
        };

        let duplicate = SaveError::io("duplicate a file descriptor");
        let memory = self.host_mem.backing(GUEST_RAM_BACKING);
        let memory = memory.expect("all RAM is in this backing").fd();
        let files = || {
            let disks = self.spec.disks().iter().zip(self.devices.disks());
            let disks = disks.map(|(spec, file)| Ok((spec.id.clone(), file.try_clone()?)));
            Ok((
                memory.try_clone_to_owned()?,
                disks.collect::<io::Result<Vec<_>>>()?,
            ))
        };
        let (memory, disks) = files().map_err(duplicate)?;
        Ok(Snapshot {
            machine,
            memory: File::from(memory),
            disks,
        })
    }

    /// Has every vCPU, including the ones that are still starting, and every worker follow
    /// `target`.
    pub(crate) fn set_target(&mut self, target: RunTarget) {
        self.devices.set_target(target);
        for handle in self.vcpu_handles.values() {
            handle.set_target(target);
        }
        // Workers that have nothing to give up do not report. What the last target led to does not
        // matter anymore.
        let parked = self.devices.parked();
        self.ready = parked
            .map(|(device, epoch)| MachineInput::Parked {
                executor: Executor::Worker(device),
                epoch,
            })
            .collect();
    }

    /// Releases the machine, unmapping guest memory only with a proof that no thread can use it.
    pub(crate) fn teardown(self, proof: Option<AllExited>) {
        let Self {
            vcpu_handles,
            vcpu_reports,
            workers,
            worker_reports,
            ready: _,
            slow_exits,
            frozen_clock: _,
            paused_cycles: _,
            captured: _,
            spec: _,
            memory: _,
            devices,
            vm,
            host_mem,
        } = self;
        info_unlimited!("Slow exits: {slow_exits}");
        drop(vcpu_handles);
        drop(vcpu_reports);
        drop(workers);
        drop(worker_reports);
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
    use std::time::Duration;

    use api::boot::BootConfig;
    use primitive::VcpuId;
    use tokio::{runtime, time};

    use super::RunningMachine;
    use crate::arch::x86_64::pvh;
    use crate::host::HostCapabilities;
    use crate::kvm::{KickSignal, KvmContext};
    use crate::lifecycle::MachineInput;
    use crate::machine::{self, Consoles, MachineSpec, MachineSpecDraft};
    use crate::vcpu::{ParkEpoch, RunTarget, VcpuReport};

    const VCPUS: u32 = 3;

    /// Waits until every vCPU has parked at `epoch`, answering slow exits meanwhile.
    async fn all_parked(machine: &mut RunningMachine, epoch: ParkEpoch) {
        let mut running: BTreeSet<_> = (0..VCPUS).map(VcpuId::new).collect();
        while !running.is_empty() {
            let report = machine.vcpu_reports.as_mut().unwrap().recv().await.unwrap();
            // One that was fast enough also reports that it stood still from the start.
            if let VcpuReport::Parked { vcpu, epoch: at } = &report
                && *at != ParkEpoch::default()
            {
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
        let machine = machine::build_machine(&ctx, &host, &spec, Consoles::default()).unwrap();
        let (mut machine, _) = RunningMachine::start(machine, KickSignal::install().unwrap());

        let scenario = async {
            let first = ParkEpoch::default().next();
            machine.set_target(RunTarget::Park(first));
            all_parked(&mut machine, first).await;

            machine.set_target(RunTarget::default());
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

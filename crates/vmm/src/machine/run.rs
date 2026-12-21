//! Resources of a launched machine: its vCPU threads, devices, KVM VM and guest memory.
//!
//! [`RunningMachine`] decides nothing. It does the shell's part of what the machine reports, and
//! executes what the decision layer (`crate::lifecycle`) asks for.

use std::collections::BTreeMap;
use std::future;
use std::mem::ManuallyDrop;
use std::thread::JoinHandle;

use memory::HostMemory;
use primitive::VcpuId;
use tokio::sync::mpsc;

use crate::devices::serial::SerialPort;
use crate::kvm::{KickSignal, KvmVm, VcpuKicker};
use crate::lifecycle::{AllExited, Executor, FaultFact, MachineInput, Spawned, StopCause};
use crate::machine::{Machine, dispatch};
use crate::vcpu::{self, REPORTS_PER_VCPU, RunTargetWriter, SlowReply, VcpuReport};

struct VcpuHandle {
    writer: RunTargetWriter,
    /// `None` until the vCPU thread reports that it started.
    kicker: Option<VcpuKicker>,
    /// `None` once the thread has been joined.
    join: Option<JoinHandle<()>>,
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
    serial: SerialPort,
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
            serial,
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
            serial,
            vm,
            host_mem,
        };
        (machine, spawned)
    }

    /// Waits for the machine to report something and does the shell's part of it.
    ///
    /// Cancel-safe: it awaits only the report itself, so dropping the future loses none.
    pub(crate) async fn next_input(&mut self) -> MachineInput {
        let Some(reports) = &mut self.vcpu_reports else {
            return future::pending().await;
        };
        match reports.recv().await {
            Some(report) => self.on_report(report),
            None => {
                self.vcpu_reports = None;
                MachineInput::ReportsClosed
            }
        }
    }

    fn on_report(&mut self, report: VcpuReport) -> MachineInput {
        match report {
            VcpuReport::Started { vcpu, kicker } => {
                if let Some(handle) = self.vcpu_handles.get_mut(&vcpu) {
                    handle.kicker = Some(kicker);
                }
                MachineInput::Started(vcpu)
            }
            VcpuReport::SlowExit(slow) => {
                let outcome = dispatch::handle_slow_access(&mut self.serial, &slow.access);
                MachineInput::SlowExit {
                    stop: outcome.stop,
                    reply: SlowReply::new(slow.reply, outcome.reply),
                }
            }
            VcpuReport::Stop { cause, .. } => MachineInput::Stop(cause),
            VcpuReport::Exited { vcpu, panicked } => {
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
        }
    }

    /// Publishes `Exit` to every vCPU and kicks the ones that have started.
    pub(crate) fn exit_all(&self) {
        for (&vcpu, handle) in &self.vcpu_handles {
            handle.writer.set_exit();
            self.kick(vcpu);
        }
    }

    /// Kicks a vCPU if it has started.
    pub(crate) fn kick(&self, vcpu: VcpuId) {
        if let Some(handle) = self.vcpu_handles.get(&vcpu)
            && let Some(kicker) = &handle.kicker
        {
            let _ = kicker.kick();
        }
    }

    /// Releases the machine, unmapping guest memory only with a proof that no thread can use it.
    pub(crate) fn teardown(self, proof: Option<AllExited>) {
        let Self {
            vcpu_handles,
            vcpu_reports,
            serial,
            vm,
            host_mem,
        } = self;
        drop(vcpu_handles);
        drop(vcpu_reports);
        drop(serial);
        drop(vm);
        if let Some(proof) = proof {
            release_host_memory(ManuallyDrop::into_inner(host_mem), proof);
        }
    }
}

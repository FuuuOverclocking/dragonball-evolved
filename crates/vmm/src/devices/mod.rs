//! Devices emulated on `vmm-main`.

pub(crate) mod block;
mod doorbells;
pub(crate) mod i8042;
mod msi_routes;
pub(crate) mod pci;
pub(crate) mod serial;

use std::collections::BTreeMap;

use primitive::{DevFn, Gpa};

use self::block::BlockDevice;
use self::pci::PciHost;
use self::serial::SerialPort;
use crate::kvm::KvmVm;
use crate::worker::WorkerReport;

/// Devices of a machine that `vmm-main` emulates.
pub(crate) struct Devices {
    pub serial: SerialPort,
    pub pci: PciHost,
    pub disks: BTreeMap<DevFn, BlockDevice>,
}

impl Devices {
    /// Reads from the BAR at `addr`. Returns whether there is one.
    pub(crate) fn read_bar(&self, addr: Gpa, data: &mut [u8]) -> bool {
        let Some(target) = self.pci.decode_memory(addr) else {
            return false;
        };
        if !self.pci.read_msix(target, data)
            && let Some(disk) = self.disks.get(&target.devfn)
        {
            disk.read(target.offset, data);
        }
        true
    }

    /// Writes to the BAR at `addr`. Returns whether there is one.
    pub(crate) fn write_bar(&mut self, vm: &KvmVm, addr: Gpa, data: &[u8]) -> bool {
        let Some(target) = self.pci.decode_memory(addr) else {
            return false;
        };
        if !self.pci.write_msix(vm, target, data)
            && let Some(disk) = self.disks.get_mut(&target.devfn)
        {
            disk.write(target.offset, data);
        }
        true
    }

    /// Has the worker of every device exit.
    pub(crate) fn exit_workers(&self) {
        for disk in self.disks.values() {
            disk.exit_worker();
        }
    }

    /// Passes on what a worker reports to its device.
    pub(crate) fn on_worker_report(&mut self, report: WorkerReport) {
        if let Some(disk) = self.disks.get_mut(&report.device()) {
            disk.on_report(report);
        }
    }
}

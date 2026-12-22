//! Devices emulated on `vmm-main`.

pub(crate) mod block;
mod doorbells;
pub(crate) mod i8042;
mod msi_routes;
pub(crate) mod pci;
pub(crate) mod serial;

use std::collections::BTreeMap;

use primitive::{Bdf, FunctionPath, Gpa};

use self::block::BlockDevice;
use self::pci::PciHost;
use self::serial::SerialPort;
use crate::kvm::KvmVm;
use crate::worker::WorkerReport;

/// Devices of a machine that `vmm-main` emulates.
pub(crate) struct Devices {
    pub serial: Option<SerialPort>,
    pub pci: PciHost,
    pub disks: BTreeMap<FunctionPath, BlockDevice>,
}

impl Devices {
    /// Writes to the configuration registers at `offset` of the function at `bdf`.
    pub(crate) fn write_config(&mut self, vm: &KvmVm, bdf: Bdf, offset: u16, data: &[u8]) {
        if let Some(reset) = self.pci.write_config(vm, bdf, offset, data)
            && let Some(disk) = self.disks.get_mut(&reset)
        {
            disk.reset();
        }
    }

    /// Reads from the BAR at `addr`. Returns whether there is one.
    pub(crate) fn read_bar(&self, addr: Gpa, data: &mut [u8]) -> bool {
        let Some(target) = self.pci.decode_memory(addr) else {
            return false;
        };
        if !self.pci.read_msix(target, data)
            && let Some(disk) = self.disks.get(&target.path)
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
            && let Some(disk) = self.disks.get_mut(&target.path)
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

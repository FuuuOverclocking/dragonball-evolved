//! Devices emulated on `vmm-main`.

pub(crate) mod custody;
mod doorbells;
pub(crate) mod i8042;
mod msi_routes;
pub(crate) mod pci;
pub(crate) mod serial;
pub(crate) mod virtio;

use std::collections::BTreeMap;

use primitive::{Bdf, FunctionPath, Gpa};

use self::pci::PciHost;
use self::serial::SerialPort;
use self::virtio::VirtioDevice;
use crate::kvm::KvmVm;
use crate::vcpu::{ParkEpoch, RunTarget};
use crate::worker::WorkerReport;

/// Devices of a machine that `vmm-main` emulates.
pub(crate) struct Devices {
    pub serial: Option<SerialPort>,
    pub pci: PciHost,
    pub virtio: BTreeMap<FunctionPath, VirtioDevice>,
}

impl Devices {
    /// Writes to the configuration registers at `offset` of the function at `bdf`.
    pub(crate) fn write_config(&mut self, vm: &KvmVm, bdf: Bdf, offset: u16, data: &[u8]) {
        if let Some(reset) = self.pci.write_config(vm, bdf, offset, data)
            && let Some(device) = self.virtio.get_mut(&reset)
        {
            device.reset();
        }
    }

    /// Reads from the BAR at `addr`. Returns whether there is one.
    pub(crate) fn read_bar(&self, addr: Gpa, data: &mut [u8]) -> bool {
        let Some(target) = self.pci.decode_memory(addr) else {
            return false;
        };
        if !self.pci.read_msix(target, data)
            && let Some(device) = self.virtio.get(&target.path)
        {
            device.read(target.offset, data);
        }
        true
    }

    /// Writes to the BAR at `addr`. Returns whether there is one.
    pub(crate) fn write_bar(&mut self, vm: &KvmVm, addr: Gpa, data: &[u8]) -> bool {
        let Some(target) = self.pci.decode_memory(addr) else {
            return false;
        };
        if !self.pci.write_msix(vm, target, data)
            && let Some(device) = self.virtio.get_mut(&target.path)
        {
            device.write(target.offset, data);
        }
        true
    }

    /// Has every device with a worker follow `target`.
    pub(crate) fn set_target(&mut self, target: RunTarget) {
        for device in self.virtio.values_mut() {
            device.set_target(target);
        }
    }

    /// Returns the devices that have parked, with the round of parking.
    pub(crate) fn parked(&self) -> impl Iterator<Item = (FunctionPath, ParkEpoch)> {
        let devices = self.virtio.iter();
        devices.filter_map(|(&path, device)| Some((path, device.parked()?)))
    }

    /// Passes on what a worker reports to its device. Returns the round of parking that the device
    /// has parked in, if any.
    pub(crate) fn on_worker_report(&mut self, report: WorkerReport) -> Option<ParkEpoch> {
        let device = self.virtio.get_mut(&report.device())?;
        device.on_report(report);
        device.parked()
    }
}

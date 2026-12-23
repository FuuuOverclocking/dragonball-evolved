//! Devices emulated on `vmm-main`.

pub(crate) mod custody;
mod doorbells;
pub(crate) mod i8042;
mod msi_routes;
pub(crate) mod pci;
pub(crate) mod power;
pub(crate) mod serial;
pub(crate) mod virtio;

use std::collections::BTreeMap;
use std::fs::File;

use ::pci::BusMismatchError;
use primitive::{Bdf, FunctionPath, Gpa};
use serde::{Deserialize, Serialize};

use self::pci::{PciHost, PciState};
use self::serial::{SerialError, SerialPort, SerialPortState};
use self::virtio::{DeviceLostError, RestoreVirtioError, VirtioDevice, VirtioDeviceState};
use crate::kvm::{KvmError, KvmVm};
use crate::vcpu::{ParkEpoch, RunTarget};
use crate::worker::WorkerReport;

/// Devices of a machine that `vmm-main` emulates.
pub(crate) struct Devices {
    pub serial: Option<SerialPort>,
    pub pci: PciHost,
    pub virtio: BTreeMap<FunctionPath, VirtioDevice>,
}

/// What the guest knows of the devices of a machine that stands still.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct DevicesState {
    serial: Option<SerialPortState>,
    pci: PciState,
    virtio: Vec<(FunctionPath, VirtioDeviceState)>,
}

/// Why devices cannot go on from the state of others.
#[derive(Debug, thiserror::Error)]
pub(crate) enum RestoreDevicesError {
    #[error(transparent)]
    Bus(#[from] BusMismatchError),
    #[error("restore the serial port: {0}")]
    Serial(#[from] SerialError),
    #[error("restore the device at {path}: {source}")]
    Virtio {
        path: FunctionPath,
        source: RestoreVirtioError,
    },
    #[error("the machine has other devices than the saved one")]
    OtherDevices,
}

impl Devices {
    /// Returns the state of the devices, which must have parked.
    pub(crate) fn save(&self) -> Result<DevicesState, DeviceLostError> {
        let virtio = self.virtio.iter();
        Ok(DevicesState {
            serial: self.serial.as_ref().map(SerialPort::save),
            pci: self.pci.save(),
            virtio: virtio
                .map(|(&path, device)| Ok((path, device.save()?)))
                .collect::<Result<_, _>>()?,
        })
    }

    /// Has new devices go on from `saved`, once they get a target. The interrupt controllers of
    /// `vm` must have their state already, because this may raise interrupts.
    pub(crate) fn restore(
        &mut self,
        vm: &KvmVm,
        saved: DevicesState,
    ) -> Result<(), RestoreDevicesError> {
        self.serial = match (self.serial.take(), saved.serial) {
            (Some(serial), Some(saved)) => Some(serial.with_saved(saved)?),
            (None, None) => None,
            _ => return Err(RestoreDevicesError::OtherDevices),
        };
        if !self
            .virtio
            .keys()
            .eq(saved.virtio.iter().map(|(path, _)| path))
        {
            return Err(RestoreDevicesError::OtherDevices);
        }
        for ((&path, device), (_, saved)) in self.virtio.iter_mut().zip(saved.virtio) {
            device
                .restore(saved)
                .map_err(|source| RestoreDevicesError::Virtio { path, source })?;
        }
        self.pci.restore(vm, &saved.pci)?;
        Ok(())
    }

    /// Returns the files behind the disks, which must have parked, in the order the disks were added:
    /// each device gets a place after those before it.
    pub(crate) fn disks(&self) -> impl Iterator<Item = &File> {
        self.virtio.values().filter_map(VirtioDevice::disk)
    }

    /// Returns when `vm` has passed on all interrupts that devices have raised and the guest
    /// accepts, so that they are part of its state.
    pub(crate) fn flush_interrupts(&mut self, vm: &KvmVm) -> Result<(), KvmError> {
        if let Some(serial) = &self.serial {
            serial.flush_interrupts(vm)?;
        }
        self.pci.flush_interrupts(vm);
        Ok(())
    }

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

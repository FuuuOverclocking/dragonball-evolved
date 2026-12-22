pub(crate) mod i8042;
mod msi_routes;
pub(crate) mod pci;
pub(crate) mod serial;

use crate::devices::pci::PciHost;
use crate::devices::serial::SerialPort;

/// Devices that `vmm-main` emulates.
pub(crate) struct Devices {
    pub serial: SerialPort,
    pub pci: PciHost,
}

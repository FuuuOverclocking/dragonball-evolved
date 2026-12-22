//! The PCI host bridge: gives the guest access to the functions behind it.

use pci::{Ecam, RootBus};
use primitive::{Bdf, Gpa};

pub(crate) struct PciHost {
    ecam: Ecam,
    bus: RootBus,
}

impl PciHost {
    pub(crate) fn new(ecam: Ecam) -> Self {
        Self {
            ecam,
            bus: RootBus::new(),
        }
    }

    /// Returns the configuration register at `addr`, or `None` if `addr` is not in the ECAM window.
    pub(crate) fn decode_config(&self, addr: Gpa) -> Option<(Bdf, u16)> {
        self.ecam.decode(addr)
    }

    pub(crate) fn read_config(&self, bdf: Bdf, offset: u16, data: &mut [u8]) {
        self.bus.read_config(bdf, offset, data);
    }

    pub(crate) fn write_config(&mut self, bdf: Bdf, offset: u16, data: &[u8]) {
        self.bus.write_config(bdf, offset, data);
    }
}

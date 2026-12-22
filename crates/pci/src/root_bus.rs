use std::collections::BTreeMap;

use primitive::{Bdf, DevFn};

use crate::config::{ClassCode, ConfigSpace, DeviceId};

/// The host bridge QEMU gives its generic PCI Express machines (`docs/specs/pci-ids.rst`). Guests
/// need no driver for it.
const HOST_BRIDGE_ID: DeviceId = DeviceId {
    vendor: 0x1b36,
    device: 0x0008,
};

const HOST_BRIDGE_CLASS: ClassCode = ClassCode {
    base: 0x06,
    sub: 0x00,
    interface: 0x00,
};

/// Bus 0 and the functions on it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RootBus {
    functions: BTreeMap<DevFn, ConfigSpace>,
}

impl RootBus {
    /// Creates a bus with nothing but the host bridge at `00.0`.
    pub fn new() -> Self {
        let host_bridge = ConfigSpace::endpoint(HOST_BRIDGE_ID, HOST_BRIDGE_CLASS);
        Self {
            functions: BTreeMap::from([(DevFn::from_raw(0), host_bridge)]),
        }
    }

    /// Reads configuration registers of the function at `bdf`; without one, all ones.
    pub fn read_config(&self, bdf: Bdf, offset: u16, data: &mut [u8]) {
        match self.functions.get(&bdf.devfn) {
            Some(function) if bdf.bus == 0 => function.read(offset, data),
            _ => data.fill(0xff),
        }
    }

    /// Writes configuration registers of the function at `bdf`, if there is one.
    pub fn write_config(&mut self, bdf: Bdf, offset: u16, data: &[u8]) {
        if bdf.bus == 0
            && let Some(function) = self.functions.get_mut(&bdf.devfn)
        {
            function.write(offset, data);
        }
    }
}

impl Default for RootBus {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use primitive::{Bdf, DevFn};

    use super::RootBus;

    #[test]
    fn only_the_host_bridge_answers() {
        let mut bus = RootBus::new();
        let id = |bus: &RootBus, number, device| {
            let devfn = DevFn::new(device, 0).unwrap();
            let mut data = [0; 4];
            bus.read_config(Bdf { bus: number, devfn }, 0, &mut data);
            u32::from_le_bytes(data)
        };
        assert_eq!(id(&bus, 0, 0), 0x0008_1b36);
        assert_eq!(id(&bus, 0, 1), u32::MAX);
        assert_eq!(id(&bus, 1, 0), u32::MAX);

        let before = bus.clone();
        for (number, device) in [(0, 1), (1, 0)] {
            let devfn = DevFn::new(device, 0).unwrap();
            bus.write_config(Bdf { bus: number, devfn }, 4, &[0xff; 4]);
        }
        assert_eq!(bus, before);
    }
}

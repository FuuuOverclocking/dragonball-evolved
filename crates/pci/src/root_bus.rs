use std::collections::BTreeMap;

use primitive::{Bdf, DevFn, Gpa, GpaRange};

use crate::bar::BarIndex;
use crate::config::{ClassCode, DeviceId};
use crate::function::Function;

/// The host bridge QEMU gives its generic PCI Express machines (`docs/specs/pci-ids.rst`). Guests
/// need no driver for it.
const HOST_BRIDGE_ID: DeviceId = DeviceId {
    vendor: 0x1b36,
    device: 0x0008,
    revision: 0,
};

const HOST_BRIDGE_CLASS: ClassCode = ClassCode {
    base: 0x06,
    sub: 0x00,
    interface: 0x00,
};

/// Every device number on the bus is taken.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("no free device number on the PCI bus")]
pub struct BusFullError;

/// Bus 0 and the functions on it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RootBus {
    functions: BTreeMap<DevFn, Function>,
}

impl RootBus {
    /// Creates a bus with nothing but the host bridge at `00.0`.
    pub fn new() -> Self {
        let host_bridge = Function::new(HOST_BRIDGE_ID, HOST_BRIDGE_CLASS);
        Self {
            functions: BTreeMap::from([(DevFn::from_raw(0), host_bridge)]),
        }
    }

    /// Puts `function` at the first free device number and returns where that is.
    pub fn add(&mut self, function: Function) -> Result<DevFn, BusFullError> {
        let devfn = (0..32)
            .filter_map(|device| DevFn::new(device, 0))
            .find(|devfn| !self.functions.contains_key(devfn))
            .ok_or(BusFullError)?;
        self.functions.insert(devfn, function);
        Ok(devfn)
    }

    /// Returns all functions on the bus.
    pub fn functions(&self) -> impl Iterator<Item = (DevFn, &Function)> {
        self.functions
            .iter()
            .map(|(&devfn, function)| (devfn, function))
    }

    pub fn function(&self, devfn: DevFn) -> Option<&Function> {
        self.functions.get(&devfn)
    }

    pub fn function_mut(&mut self, devfn: DevFn) -> Option<&mut Function> {
        self.functions.get_mut(&devfn)
    }

    /// Returns the function that answers for `addr`, and the BAR and offset it does so at.
    ///
    /// `window` has the addresses that reach the bus. If the guest has functions overlap, the one
    /// with the lowest number answers.
    pub fn decode_memory(&self, window: &GpaRange, addr: Gpa) -> Option<(DevFn, BarIndex, u64)> {
        self.functions().find_map(|(devfn, function)| {
            let (bar, offset) = function.decode_memory(window, addr)?;
            Some((devfn, bar, offset))
        })
    }

    /// Reads configuration registers of the function at `bdf`; without one, all ones.
    pub fn read_config(&self, bdf: Bdf, offset: u16, data: &mut [u8]) {
        match self.functions.get(&bdf.devfn) {
            Some(function) if bdf.bus == 0 => function.read_config(offset, data),
            _ => data.fill(0xff),
        }
    }

    /// Writes configuration registers of the function at `bdf`, if there is one.
    pub fn write_config(&mut self, bdf: Bdf, offset: u16, data: &[u8]) {
        if bdf.bus == 0
            && let Some(function) = self.functions.get_mut(&bdf.devfn)
        {
            function.write_config(offset, data);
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

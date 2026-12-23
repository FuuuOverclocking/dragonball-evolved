//! Root ports: bridges on the root bus, each with one device behind it.

use primitive::{Blob, DevFn, GpaRange};
use serde::{Deserialize, Serialize};

use crate::config::{ClassCode, ConfigSpace, DeviceId};
use crate::express::{self, Role};
use crate::function::{Function, FunctionState};

/// The root port QEMU offers for any use (`docs/specs/pci-ids.rst`). Guests drive it as they do all
/// PCI Express ports.
const ROOT_PORT_ID: DeviceId = DeviceId {
    vendor: 0x1b36,
    device: 0x000c,
    revision: 0,
};

const BRIDGE_CLASS: ClassCode = ClassCode {
    base: 0x06,
    sub: 0x04,
    interface: 0x00,
};

// Registers of the type 1 header (PCI Express Base Specification 7.5.1.3). The I/O window reads as
// zero, which means that there is none.
const HEADER_TYPE: usize = 0x0e;
const PRIMARY_BUS: usize = 0x18;
const SECONDARY_BUS: usize = 0x19;
const SUBORDINATE_BUS: usize = 0x1a;
const MEMORY_BASE: usize = 0x20;
const MEMORY_LIMIT: usize = 0x22;
const PREFETCHABLE_BASE: usize = 0x24;
const PREFETCHABLE_LIMIT: usize = 0x26;
const PREFETCHABLE_BASE_UPPER: usize = 0x28;
const PREFETCHABLE_LIMIT_UPPER: usize = 0x2c;
const BRIDGE_CONTROL: usize = 0x3e;

const HEADER_TYPE_BRIDGE: u8 = 1;
/// The bits of a memory base or limit that hold address bits 31:20. The others tell its kind.
const WINDOW_ADDRESS: u16 = 0xfff0;
const WINDOW_64_BIT: u16 = 1;
const SECONDARY_BUS_RESET: u16 = 1 << 6;

/// Buses a port claims configuration accesses to. Empty if the last one is below the first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct BusRange {
    pub secondary: u8,
    pub subordinate: u8,
}

impl BusRange {
    const fn contains(self, bus: u8) -> bool {
        self.secondary <= bus && bus <= self.subordinate
    }
}

/// Returns the port that accesses to `bus` go to, or `None` if they go nowhere.
///
/// The guest may have ports overlap, and does so while it numbers the buses. The first one counts,
/// and none takes bus 0 from the root complex.
pub(crate) fn route<P>(bus: u8, ports: impl IntoIterator<Item = (P, BusRange)>) -> Option<P> {
    if bus == 0 {
        return None;
    }
    for (port, buses) in ports {
        if buses.contains(bus) {
            return Some(port);
        }
    }
    None
}

/// Addresses from `base` to the end of the 1 MiB that starts at `limit`. The guest closes a window by
/// having it end before it starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Window {
    base: u64,
    limit: u64,
}

impl Window {
    /// Whether all of `start..=last` is in the window.
    const fn contains(self, start: u64, last: u64) -> bool {
        self.base <= start && last <= self.limit | 0xf_ffff
    }
}

/// The registers of a root port, and of the device behind it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct RootPortState {
    config: Blob,
    device: FunctionState,
}

/// A root port and the device behind it, which is function 0 of device 0 on the secondary bus.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RootPort {
    config: ConfigSpace,
    device: Function,
    /// The device as it was before the guest touched it.
    pristine: Function,
}

impl RootPort {
    /// Creates the port at device `number` of the root bus.
    pub(crate) fn new(number: u8, device: Function) -> Self {
        let mut config = ConfigSpace::new(ROOT_PORT_ID, BRIDGE_CLASS);
        config.define(HEADER_TYPE, [HEADER_TYPE_BRIDGE], [0]);
        for bus in [PRIMARY_BUS, SECONDARY_BUS, SUBORDINATE_BUS] {
            config.define(bus, [0], [0xff]);
        }
        let address = WINDOW_ADDRESS.to_le_bytes();
        for register in [MEMORY_BASE, MEMORY_LIMIT] {
            config.define(register, [0; 2], address);
        }
        for register in [PREFETCHABLE_BASE, PREFETCHABLE_LIMIT] {
            config.define(register, WINDOW_64_BIT.to_le_bytes(), address);
        }
        for register in [PREFETCHABLE_BASE_UPPER, PREFETCHABLE_LIMIT_UPPER] {
            config.define(register, [0; 4], [0xff; 4]);
        }
        config.define(BRIDGE_CONTROL, [0; 2], SECONDARY_BUS_RESET.to_le_bytes());
        let (body, writable) = express::capability(Role::RootPort { number });
        config.add_capability(express::CAPABILITY_ID, body, writable);

        let device = device.with_role(Role::Endpoint);
        Self {
            config,
            pristine: device.clone(),
            device,
        }
    }

    pub(crate) fn save(&self) -> RootPortState {
        RootPortState {
            config: self.config.save(),
            device: self.device.save(),
        }
    }

    /// Returns `None` if `saved` is of another port, or one with another device.
    pub(crate) fn with_saved(self, saved: &RootPortState) -> Option<Self> {
        Some(Self {
            config: self.config.with_saved(&saved.config)?,
            device: self.device.with_saved(&saved.device)?,
            pristine: self.pristine,
        })
    }

    /// Returns the device whether or not the guest can reach it.
    pub(crate) fn device(&self) -> &Function {
        &self.device
    }

    pub(crate) fn device_mut(&mut self) -> &mut Function {
        &mut self.device
    }

    pub(crate) fn buses(&self) -> BusRange {
        let [secondary] = self.config.get(SECONDARY_BUS);
        let [subordinate] = self.config.get(SUBORDINATE_BUS);
        BusRange {
            secondary,
            subordinate,
        }
    }

    /// Whether the port passes on accesses to all of `range`.
    pub(crate) fn passes(&self, range: &GpaRange) -> bool {
        let (start, last) = (range.start().raw(), range.last().raw());
        self.config.memory_enabled()
            && !self.holds_reset()
            && self
                .windows()
                .iter()
                .any(|window| window.contains(start, last))
    }

    /// Whether the device can access memory through the port, which includes sending MSIs.
    pub(crate) fn passes_requests(&self) -> bool {
        self.config.bus_master() && !self.holds_reset()
    }

    /// Returns the memory window and the prefetchable one.
    fn windows(&self) -> [Window; 2] {
        let low = |register| u64::from(self.config.get_u16(register) & WINDOW_ADDRESS) << 16;
        let upper = |register| u64::from(u32::from_le_bytes(self.config.get(register))) << 32;
        [
            Window {
                base: low(MEMORY_BASE),
                limit: low(MEMORY_LIMIT),
            },
            Window {
                base: low(PREFETCHABLE_BASE) | upper(PREFETCHABLE_BASE_UPPER),
                limit: low(PREFETCHABLE_LIMIT) | upper(PREFETCHABLE_LIMIT_UPPER),
            },
        ]
    }

    /// Whether the guest is keeping the device in reset.
    fn holds_reset(&self) -> bool {
        self.config.get_u16(BRIDGE_CONTROL) & SECONDARY_BUS_RESET != 0
    }

    pub(crate) fn read_config(&self, offset: u16, data: &mut [u8]) {
        self.config.read(offset, data);
    }

    /// Writes the registers of the port. Returns whether that reset the device.
    pub(crate) fn write_config(&mut self, offset: u16, data: &[u8]) -> bool {
        let held = self.holds_reset();
        self.config.write(offset, data);
        let resets = !held && self.holds_reset();
        if resets {
            self.device = self.pristine.clone();
        }
        resets
    }

    /// Returns the device, if it is at `bus` and `devfn` and answers.
    pub(crate) fn device_at(&self, bus: u8, devfn: DevFn) -> Option<&Function> {
        self.is_device_at(bus, devfn).then_some(&self.device)
    }

    pub(crate) fn device_at_mut(&mut self, bus: u8, devfn: DevFn) -> Option<&mut Function> {
        self.is_device_at(bus, devfn).then_some(&mut self.device)
    }

    fn is_device_at(&self, bus: u8, devfn: DevFn) -> bool {
        bus == self.buses().secondary && devfn == DevFn::from_raw(0) && !self.holds_reset()
    }
}

#[cfg(test)]
mod tests {
    use super::{BusRange, Window, route};

    #[test]
    fn the_first_port_that_claims_a_bus_gets_it() {
        let buses = |secondary, subordinate| BusRange {
            secondary,
            subordinate,
        };
        let ports = [
            buses(0, 0),
            buses(3, 1),
            buses(2, 5),
            buses(2, 2),
            buses(6, 255),
        ];
        let route = |bus| route(bus, ports.into_iter().enumerate());
        assert_eq!(route(0), None);
        assert_eq!(route(1), None);
        assert_eq!(route(2), Some(2));
        assert_eq!(route(5), Some(2));
        assert_eq!(route(255), Some(4));
    }

    #[test]
    fn a_window_ends_with_the_mebibyte_of_its_limit() {
        let window = |base, limit| Window { base, limit };
        assert!(window(0xc000_0000, 0xc000_0000).contains(0xc000_0000, 0xc00f_ffff));
        assert!(!window(0xc000_0000, 0xc000_0000).contains(0xc000_0000, 0xc010_0000));
        assert!(!window(0xc010_0000, 0xc000_0000).contains(0xc000_0000, 0xc000_0000));
        assert!(window(0, !0xf_ffff).contains(0, u64::MAX));
    }
}

#[cfg(kani)]
mod proofs {
    use super::{BusRange, Window, route};

    #[kani::proof]
    #[kani::unwind(5)]
    fn each_bus_goes_to_the_first_port_that_claims_it() {
        let ports: [(u8, u8); 4] = kani::any();
        let ports = ports.map(|(secondary, subordinate)| BusRange {
            secondary,
            subordinate,
        });
        let bus: u8 = kani::any();
        let claims = |port: usize| bus != 0 && ports[port].contains(bus);

        let routed = route(bus, [0, 1, 2, 3].map(|port| (port, ports[port])));
        let other: usize = kani::any();
        kani::assume(other < ports.len());
        match routed {
            Some(port) => assert!(claims(port) && (other >= port || !claims(other))),
            None => assert!(!claims(other)),
        }
    }

    #[kani::proof]
    fn a_closed_window_contains_nothing() {
        // The guest cannot write the low 20 bits.
        let (base, limit): (u64, u64) = kani::any();
        let window = Window {
            base: base & !0xf_ffff,
            limit: limit & !0xf_ffff,
        };
        let (start, last): (u64, u64) = kani::any();
        kani::assume(start <= last);
        if window.contains(start, last) {
            assert!(window.base <= window.limit);
        }
    }
}

use std::collections::BTreeMap;

use primitive::{Bdf, DevFn, FunctionPath, Gpa, GpaRange, MsiMessage};
use serde::{Deserialize, Serialize};

use crate::bar::BarIndex;
use crate::config::{ClassCode, DeviceId};
use crate::express::Role;
use crate::function::{Function, FunctionState};
use crate::root_port::{self, RootPort, RootPortState};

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

/// The state is of a bus with something else on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("PCI device {0} is not the one that was saved")]
pub struct BusMismatchError(FunctionPath);

/// What the guest has made of the registers of all functions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct BusState {
    slots: BTreeMap<DevFn, SlotState>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum SlotState {
    Device(FunctionState),
    Port(RootPortState),
}

/// What is at a device number of the root bus.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Slot {
    Device(Function),
    Port(Box<RootPort>),
}

/// Bus 0 and everything behind it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RootBus {
    slots: BTreeMap<DevFn, Slot>,
}

impl RootBus {
    /// Creates a bus with nothing but the host bridge at `00.0`.
    pub fn new() -> Self {
        let host_bridge = Function::new(HOST_BRIDGE_ID, HOST_BRIDGE_CLASS);
        Self {
            slots: BTreeMap::from([(DevFn::from_raw(0), Slot::Device(host_bridge))]),
        }
    }

    /// Puts `function` at the first free device number of the root bus.
    pub fn add(&mut self, function: Function) -> Result<FunctionPath, BusFullError> {
        let devfn = self.free_devfn()?;
        let device = function.with_role(Role::IntegratedEndpoint);
        self.slots.insert(devfn, Slot::Device(device));
        Ok(FunctionPath::on_root_bus(devfn))
    }

    /// Puts `function` behind a new root port, at the first free device number of the root bus.
    pub fn add_behind_port(&mut self, function: Function) -> Result<FunctionPath, BusFullError> {
        let devfn = self.free_devfn()?;
        let port = RootPort::new(devfn.device(), function);
        self.slots.insert(devfn, Slot::Port(Box::new(port)));
        Ok(FunctionPath::behind_port(devfn, DevFn::from_raw(0)))
    }

    pub fn save(&self) -> BusState {
        let slots = self.slots.iter().map(|(&devfn, slot)| {
            let state = match slot {
                Slot::Device(function) => SlotState::Device(function.save()),
                Slot::Port(port) => SlotState::Port(port.save()),
            };
            (devfn, state)
        });
        BusState {
            slots: slots.collect(),
        }
    }

    /// Returns this bus with the registers in `saved`, which must be of one with the same functions.
    pub fn with_saved(mut self, saved: &BusState) -> Result<Self, BusMismatchError> {
        let mut slots = BTreeMap::new();
        for (&devfn, state) in &saved.slots {
            let slot = match (self.slots.remove(&devfn), state) {
                (Some(Slot::Device(function)), SlotState::Device(state)) => {
                    function.with_saved(state).map(Slot::Device)
                }
                (Some(Slot::Port(port)), SlotState::Port(state)) => port
                    .with_saved(state)
                    .map(|port| Slot::Port(Box::new(port))),
                _ => None,
            };
            let path = FunctionPath::on_root_bus(devfn);
            slots.insert(devfn, slot.ok_or(BusMismatchError(path))?);
        }
        match self.slots.keys().next() {
            None => Ok(Self { slots }),
            Some(&devfn) => Err(BusMismatchError(FunctionPath::on_root_bus(devfn))),
        }
    }

    fn free_devfn(&self) -> Result<DevFn, BusFullError> {
        (0..32)
            .filter_map(|device| DevFn::new(device, 0))
            .find(|devfn| !self.slots.contains_key(devfn))
            .ok_or(BusFullError)
    }

    /// Returns all functions except ports, each with the port it is behind.
    fn functions(&self) -> impl Iterator<Item = (FunctionPath, &Function, Option<&RootPort>)> {
        self.slots.iter().map(|(&devfn, slot)| match slot {
            Slot::Device(function) => (FunctionPath::on_root_bus(devfn), function, None),
            Slot::Port(port) => {
                let path = FunctionPath::behind_port(devfn, DevFn::from_raw(0));
                (path, port.device(), Some(&**port))
            }
        })
    }

    /// Returns a function, whether or not the guest can reach it.
    pub fn function(&self, path: FunctionPath) -> Option<&Function> {
        let mut functions = self.functions();
        functions.find_map(|(other, function, _)| (other == path).then_some(function))
    }

    /// Like [`Self::function`], to change the function.
    pub fn function_mut(&mut self, path: FunctionPath) -> Option<&mut Function> {
        let slot = self.slots.get_mut(&path.port().unwrap_or(path.devfn()))?;
        match (slot, path.port()) {
            (Slot::Device(function), None) => Some(function),
            (Slot::Port(port), Some(_)) if path.devfn() == DevFn::from_raw(0) => {
                Some(port.device_mut())
            }
            _ => None,
        }
    }

    /// Returns the function that answers for `addr`, and the BAR and offset it does so at.
    ///
    /// `window` has the addresses that reach the root bus. If the guest has functions overlap, the
    /// one with the lowest device number on the root bus answers, or whose port has it.
    pub fn decode_memory(
        &self,
        window: &GpaRange,
        addr: Gpa,
    ) -> Option<(FunctionPath, BarIndex, u64)> {
        self.functions().find_map(|(path, function, port)| {
            let (bar, offset) = function.decode_memory(is_passed(window, port), addr)?;
            Some((path, bar, offset))
        })
    }

    /// Returns where the guest finds `offset` of a BAR, or `None` if it does not reach it.
    ///
    /// This is the inverse of [`Self::decode_memory`].
    pub fn locate(
        &self,
        window: &GpaRange,
        path: FunctionPath,
        bar: BarIndex,
        offset: u64,
    ) -> Option<Gpa> {
        let (_, function, port) = self.functions().find(|&(other, ..)| other == path)?;
        let addr = function.locate(is_passed(window, port), bar, offset)?;
        (self.decode_memory(window, addr) == Some((path, bar, offset))).then_some(addr)
    }

    /// Returns the MSI-X vectors that functions may send right now, with their messages.
    pub fn deliverable_msis(&self) -> impl Iterator<Item = ((FunctionPath, u16), MsiMessage)> {
        self.functions()
            .filter(|(_, _, port)| port.is_none_or(RootPort::passes_requests))
            .flat_map(|(path, function, _)| {
                let msis = function.deliverable_msis();
                msis.map(move |(vector, message)| ((path, vector), message))
            })
    }

    /// Reads configuration registers of the function at `bdf`; without one, all ones.
    pub fn read_config(&self, bdf: Bdf, offset: u16, data: &mut [u8]) {
        let Bdf { bus, devfn } = bdf;
        let slot = if bus == 0 {
            self.slots.get(&devfn)
        } else {
            self.port_to(bus).and_then(|port| self.slots.get(&port))
        };
        match slot {
            Some(Slot::Device(function)) => return function.read_config(offset, data),
            Some(Slot::Port(port)) if bus == 0 => return port.read_config(offset, data),
            Some(Slot::Port(port)) => {
                if let Some(function) = port.device_at(bus, devfn) {
                    return function.read_config(offset, data);
                }
            }
            None => {}
        }
        data.fill(0xff);
    }

    /// Writes configuration registers of the function at `bdf`, if there is one.
    ///
    /// Returns the function that this reset, if any. Its registers here have their first values
    /// again, but the device itself is up to the caller.
    #[must_use]
    pub fn write_config(&mut self, bdf: Bdf, offset: u16, data: &[u8]) -> Option<FunctionPath> {
        let Bdf { bus, devfn } = bdf;
        let slot = if bus == 0 { devfn } else { self.port_to(bus)? };
        match self.slots.get_mut(&slot)? {
            Slot::Device(function) => function.write_config(offset, data),
            Slot::Port(port) if bus == 0 => {
                let resets = port.write_config(offset, data);
                return resets.then(|| FunctionPath::behind_port(slot, DevFn::from_raw(0)));
            }
            Slot::Port(port) => port.device_at_mut(bus, devfn)?.write_config(offset, data),
        }
        None
    }

    /// Returns the port that configuration accesses to `bus` go to.
    fn port_to(&self, bus: u8) -> Option<DevFn> {
        let ports = self.slots.iter().filter_map(|(&devfn, slot)| match slot {
            Slot::Port(port) => Some((devfn, port.buses())),
            Slot::Device(_) => None,
        });
        root_port::route(bus, ports)
    }
}

/// Returns whether accesses to all of a range get through `window`, and through `port` if there is
/// one.
fn is_passed(window: &GpaRange, port: Option<&RootPort>) -> impl Fn(&GpaRange) -> bool {
    move |range| window.contains_range(range) && port.is_none_or(|port| port.passes(range))
}

impl Default for RootBus {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use primitive::{Bdf, DevFn, FunctionPath, GpaRange, Pow2};
    use proptest::prelude::*;

    use super::RootBus;
    use crate::bar::{Bar, BarIndex, BarWidth};
    use crate::config::{ClassCode, DeviceId};
    use crate::function::Function;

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
            let reset = bus.write_config(Bdf { bus: number, devfn }, 4, &[0xff; 4]);
            assert_eq!(reset, None);
        }
        assert_eq!(bus, before);
    }

    const MIB: u64 = 1 << 20;
    const WINDOW: u64 = 0xc000_0000;

    const COMMAND: u16 = 0x04;
    const COMMAND_MEMORY: u8 = 0b010;
    const BUSES: u16 = 0x18;
    const MEMORY_WINDOW: u16 = 0x20;
    const PREFETCHABLE_WINDOW: u16 = 0x24;
    const BRIDGE_CONTROL: u16 = 0x3e;

    fn function_with_bars() -> Function {
        let id = DeviceId {
            vendor: 0x1234,
            device: 0x5678,
            revision: 0,
        };
        let class = ClassCode {
            base: 0xff,
            sub: 0,
            interface: 0,
        };
        let bar = |index, width, size| {
            let index = BarIndex::new(index).unwrap();
            Bar::new(index, width, Pow2::new(size).unwrap()).unwrap()
        };
        Function::new(id, class)
            .with_bar(bar(0, BarWidth::Bits32, MIB))
            .with_bar(bar(2, BarWidth::Bits64, 2 * MIB))
    }

    /// Returns where the guest finds the function at `path` if ports have their device number as
    /// the number of the bus behind them.
    fn bdf(path: FunctionPath) -> Bdf {
        Bdf {
            bus: path.port().map_or(0, DevFn::device),
            devfn: path.devfn(),
        }
    }

    fn port_bdf(path: FunctionPath) -> Bdf {
        let devfn = path.port().expect("the function is behind a port");
        Bdf { bus: 0, devfn }
    }

    /// Adds a function behind a port, and gives its bus a number.
    fn add_behind_port(bus: &mut RootBus) -> FunctionPath {
        let path = bus.add_behind_port(function_with_bars()).unwrap();
        let number = bdf(path).bus;
        assert_eq!(
            bus.write_config(port_bdf(path), BUSES, &[0, number, number]),
            None
        );
        path
    }

    fn vendor(bus: &RootBus, bdf: Bdf) -> u16 {
        let mut data = [0; 2];
        bus.read_config(bdf, 0, &mut data);
        u16::from_le_bytes(data)
    }

    #[test]
    fn a_function_behind_a_port_is_where_the_guest_numbers_its_bus() {
        let mut bus = RootBus::new();
        let path = bus.add_behind_port(function_with_bars()).unwrap();
        assert_eq!(vendor(&bus, port_bdf(path)), 0x1b36);

        let at = |bus, device| Bdf {
            bus,
            devfn: DevFn::new(device, 0).unwrap(),
        };
        assert_eq!(vendor(&bus, at(1, 0)), 0xffff);
        assert_eq!(bus.write_config(port_bdf(path), BUSES, &[0, 7, 9]), None);
        assert_eq!(vendor(&bus, at(7, 0)), 0x1234);
        // A link has nothing but device 0 at its end, and no bus follows.
        assert_eq!(vendor(&bus, at(7, 1)), 0xffff);
        assert_eq!(vendor(&bus, at(8, 0)), 0xffff);
        // Nobody can take bus 0 away.
        assert_eq!(bus.write_config(port_bdf(path), BUSES, &[0, 0, 9]), None);
        assert_eq!(vendor(&bus, at(0, 0)), 0x1b36);
    }

    #[test]
    fn a_secondary_bus_reset_restores_the_function_and_hides_it_meanwhile() {
        let mut bus = RootBus::new();
        let path = add_behind_port(&mut bus);
        let pristine = bus.function(path).unwrap().clone();
        assert_eq!(
            bus.write_config(bdf(path), COMMAND, &[COMMAND_MEMORY]),
            None
        );
        assert_ne!(bus.function(path), Some(&pristine));

        let port = port_bdf(path);
        let reset = |bus: &mut RootBus, on: bool| {
            bus.write_config(port, BRIDGE_CONTROL, &[u8::from(on) << 6, 0])
        };
        assert_eq!(reset(&mut bus, true), Some(path));
        assert_eq!(bus.function(path), Some(&pristine));
        assert_eq!(vendor(&bus, bdf(path)), 0xffff);
        assert_eq!(
            bus.write_config(bdf(path), COMMAND, &[COMMAND_MEMORY]),
            None
        );
        assert_eq!(bus.function(path), Some(&pristine));

        // It is reset once, not for as long as the bit is set.
        assert_eq!(reset(&mut bus, true), None);
        assert_eq!(reset(&mut bus, false), None);
        assert_eq!(vendor(&bus, bdf(path)), 0x1234);
    }

    #[test]
    fn a_new_bus_with_the_same_functions_can_go_on() {
        let new = || {
            let mut bus = RootBus::new();
            bus.add(function_with_bars()).unwrap();
            let path = bus.add_behind_port(function_with_bars()).unwrap();
            (bus, path)
        };
        let (mut bus, path) = new();
        let _ = bus.write_config(port_bdf(path), BUSES, &[0, 2, 2]);
        let _ = bus.write_config(bdf(path), COMMAND, &[COMMAND_MEMORY]);
        // Held in reset, which has already happened.
        let held = {
            let mut bus = bus.clone();
            let _ = bus.write_config(port_bdf(path), BRIDGE_CONTROL, &[1 << 6, 0]);
            bus
        };
        for bus in [bus, held] {
            assert_eq!(new().0.with_saved(&bus.save()), Ok(bus));
        }

        let saved = new().0.save();
        let mut fewer = RootBus::new();
        assert!(fewer.clone().with_saved(&saved).is_err());
        fewer.add_behind_port(function_with_bars()).unwrap();
        fewer.add(function_with_bars()).unwrap();
        assert!(fewer.with_saved(&saved).is_err());
        let (mut more, _) = new();
        more.add(function_with_bars()).unwrap();
        assert!(more.with_saved(&saved).is_err());
    }

    #[test]
    fn a_port_passes_on_what_is_in_one_of_its_windows() {
        let mut bus = RootBus::new();
        let path = add_behind_port(&mut bus);
        let window = GpaRange::from_start_len(WINDOW.into(), 256 * MIB).unwrap();
        let bar = BarIndex::new(0).unwrap();
        let addr = WINDOW + 3 * MIB;
        let _ = bus.write_config(bdf(path), 0x10, &(addr as u32).to_le_bytes());
        let _ = bus.write_config(bdf(path), COMMAND, &[COMMAND_MEMORY]);
        let _ = bus.write_config(port_bdf(path), COMMAND, &[COMMAND_MEMORY]);
        // The guest closes a window by having it end before it starts.
        let closed = [0xf0, 0xff, 0, 0];
        let open = [0x20, 0xc0, 0x30, 0xc0];
        for register in [MEMORY_WINDOW, PREFETCHABLE_WINDOW] {
            for register in [MEMORY_WINDOW, PREFETCHABLE_WINDOW] {
                let _ = bus.write_config(port_bdf(path), register, &closed);
            }
            assert_eq!(bus.locate(&window, path, bar, 8), None);
            let _ = bus.write_config(port_bdf(path), register, &open);
            assert_eq!(bus.locate(&window, path, bar, 8), Some((addr + 8).into()));
        }
        let _ = bus.write_config(port_bdf(path), COMMAND, &[0]);
        assert_eq!(bus.locate(&window, path, bar, 8), None);
    }

    proptest! {
        /// Addresses are close together, so that BARs often overlap or are partly outside.
        #[test]
        fn locating_is_the_inverse_of_decoding(
            functions in prop::array::uniform4((any::<bool>(), 0..8_u64, 0..8_u64, 0..4_u8)),
            windows in prop::array::uniform4((0..8_u16, 0..8_u16)),
            addr in 0..8_u64,
        ) {
            let window =
                GpaRange::new((WINDOW + MIB).into(), (WINDOW + 6 * MIB - 1).into()).unwrap();
            let mut bus = RootBus::new();
            let mut targets = Vec::new();
            for ((is_behind_port, bar0, bar2, enabled), (base, limit)) in
                functions.into_iter().zip(windows)
            {
                let path = if is_behind_port {
                    let path = add_behind_port(&mut bus);
                    let register = |mib: u16| ((WINDOW >> 16) as u16 | mib << 4).to_le_bytes();
                    let [base, limit] = [base, limit].map(register);
                    let port = port_bdf(path);
                    let _ = bus.write_config(port, MEMORY_WINDOW, &[base, limit].concat());
                    let _ = bus.write_config(port, COMMAND, &[enabled]);
                    path
                } else {
                    bus.add(function_with_bars()).unwrap()
                };
                for (register, mib) in [(0x10, bar0), (0x18, bar2)] {
                    let addr = (WINDOW + mib * MIB) as u32;
                    let _ = bus.write_config(bdf(path), register, &addr.to_le_bytes());
                }
                let _ = bus.write_config(bdf(path), COMMAND, &[COMMAND_MEMORY]);
                let bars = [(0, 0x10), (2, 0x10), (2, MIB + 0x10)];
                targets.extend(bars.map(|(bar, offset)| {
                    (path, BarIndex::new(bar).unwrap(), offset)
                }));
            }

            let addr = (WINDOW + addr * MIB + 0x10).into();
            let decoded = bus.decode_memory(&window, addr);
            for (path, bar, offset) in targets {
                let located = bus.locate(&window, path, bar, offset) == Some(addr);
                prop_assert_eq!(located, decoded == Some((path, bar, offset)));
            }
        }
    }
}

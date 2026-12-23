use primitive::{Blob, Gpa};

use crate::bar::{Bar, BarWidth};
use crate::registers::Registers;

/// Size of the configuration space of a PCI Express function.
const CONFIG_SPACE_SIZE: usize = 4096;

// Registers that all functions have, and the BARs of those with a type 0 header (PCI Express Base
// Specification 7.5.1.1 and 7.5.1.2).
const VENDOR_ID: usize = 0x00;
const DEVICE_ID: usize = 0x02;
const COMMAND: usize = 0x04;
const STATUS: usize = 0x06;
const REVISION_ID: usize = 0x08;
const CLASS_CODE: usize = 0x09;
const BAR0: usize = 0x10;
const CAPABILITIES_POINTER: usize = 0x34;

/// Where the header ends and capabilities start.
const CAPABILITIES_START: usize = 0x40;
/// Where the registers that only PCI Express has start.
const CAPABILITIES_END: usize = 0x100;

const COMMAND_MEMORY_SPACE: u16 = 1 << 1;
const COMMAND_BUS_MASTER: u16 = 1 << 2;
const STATUS_CAPABILITIES_LIST: u16 = 1 << 4;
const BAR_TYPE_64_BIT: u64 = 0b10 << 1;

/// Which device a function is, which drivers bind to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeviceId {
    pub vendor: u16,
    pub device: u16,
    pub revision: u8,
}

/// What kind of device a function is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClassCode {
    pub base: u8,
    pub sub: u8,
    pub interface: u8,
}

/// Configuration registers of one function. It has a type 0 header, unless more is defined.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ConfigSpace {
    registers: Registers,
    /// Where the next capability goes.
    capabilities_end: usize,
}

impl ConfigSpace {
    pub(crate) fn new(id: DeviceId, class: ClassCode) -> Self {
        let mut registers = Registers::new(CONFIG_SPACE_SIZE);
        registers.define(VENDOR_ID, id.vendor.to_le_bytes(), [0; 2]);
        registers.define(DEVICE_ID, id.device.to_le_bytes(), [0; 2]);
        registers.define(REVISION_ID, [id.revision], [0]);
        let class = [class.interface, class.sub, class.base];
        registers.define(CLASS_CODE, class, [0; 3]);
        let command = COMMAND_MEMORY_SPACE | COMMAND_BUS_MASTER;
        registers.define(COMMAND, [0; 2], command.to_le_bytes());
        Self {
            registers,
            capabilities_end: CAPABILITIES_START,
        }
    }

    /// Defines the registers of `bar`, with address 0.
    pub(crate) fn add_bar(&mut self, bar: Bar) {
        let offset = bar_offset(bar);
        // The guest learns the size of a BAR from the address bits it cannot change.
        let address_bits = !(bar.size().get() - 1);
        match bar.width() {
            BarWidth::Bits32 => {
                let writable = address_bits as u32;
                self.registers
                    .define(offset, [0; 4], writable.to_le_bytes());
            }
            BarWidth::Bits64 => {
                let value = BAR_TYPE_64_BIT.to_le_bytes();
                self.registers
                    .define(offset, value, address_bits.to_le_bytes());
            }
        }
    }

    /// Returns the address in the registers of `bar`, whether or not it is in use.
    pub(crate) fn bar_address(&self, bar: Bar) -> Gpa {
        let offset = bar_offset(bar);
        let raw = match bar.width() {
            BarWidth::Bits32 => u32::from_le_bytes(self.registers.get(offset)).into(),
            BarWidth::Bits64 => u64::from_le_bytes(self.registers.get(offset)),
        };
        Gpa::new(raw & !(bar.size().get() - 1))
    }

    /// Adds a capability and returns the offset of its header. `body` follows the two bytes of the
    /// header, and `writable` has the bits of `body` the guest may change.
    ///
    /// # Panics
    ///
    /// If the capabilities do not fit. Only the VMM adds capabilities, and few of them.
    pub(crate) fn add_capability<const N: usize>(
        &mut self,
        id: u8,
        body: [u8; N],
        writable: [u8; N],
    ) -> usize {
        let offset = self.capabilities_end;
        let end = (offset + 2 + N).next_multiple_of(4);
        assert!(end <= CAPABILITIES_END, "too many capabilities");

        let [next] = self.registers.get(CAPABILITIES_POINTER);
        self.registers.define(offset, [id, next], [0; 2]);
        self.registers.define(offset + 2, body, writable);
        self.registers
            .define(CAPABILITIES_POINTER, [offset as u8], [0]);
        let status = STATUS_CAPABILITIES_LIST.to_le_bytes();
        self.registers.define(STATUS, status, [0; 2]);
        self.capabilities_end = end;
        offset
    }

    /// Defines another register, like [`Registers::define`].
    pub(crate) fn define<const N: usize>(
        &mut self,
        offset: usize,
        value: [u8; N],
        writable: [u8; N],
    ) {
        self.registers.define(offset, value, writable);
    }

    /// Returns the register at `offset`.
    pub(crate) fn get<const N: usize>(&self, offset: usize) -> [u8; N] {
        self.registers.get(offset)
    }

    /// Returns the 16-bit register at `offset`.
    pub(crate) fn get_u16(&self, offset: usize) -> u16 {
        u16::from_le_bytes(self.get(offset))
    }

    /// Whether the function answers at the addresses in its BARs.
    pub(crate) fn memory_enabled(&self) -> bool {
        self.get_u16(COMMAND) & COMMAND_MEMORY_SPACE != 0
    }

    /// Whether the function may access memory, which includes sending MSIs.
    pub(crate) fn bus_master(&self) -> bool {
        self.get_u16(COMMAND) & COMMAND_BUS_MASTER != 0
    }

    pub(crate) fn read(&self, offset: u16, data: &mut [u8]) {
        self.registers.read(offset.into(), data);
    }

    pub(crate) fn write(&mut self, offset: u16, data: &[u8]) {
        self.registers.write(offset.into(), data);
    }

    pub(crate) fn save(&self) -> Blob {
        self.registers.save()
    }

    /// Returns `None` if `saved` is of another function.
    pub(crate) fn with_saved(self, saved: &Blob) -> Option<Self> {
        Some(Self {
            registers: self.registers.with_saved(saved)?,
            ..self
        })
    }
}

fn bar_offset(bar: Bar) -> usize {
    BAR0 + 4 * usize::from(bar.index().raw())
}

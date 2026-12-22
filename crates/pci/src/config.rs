/// Size of the configuration space of a PCI Express function.
const CONFIG_SPACE_SIZE: usize = 4096;

// Registers of the common header (PCI Express Base Specification 7.5.1.1).
const VENDOR_ID: usize = 0x00;
const DEVICE_ID: usize = 0x02;
const COMMAND: usize = 0x04;
const CLASS_CODE: usize = 0x09;

const COMMAND_MEMORY_SPACE: u16 = 1 << 1;
const COMMAND_BUS_MASTER: u16 = 1 << 2;

/// Vendor and device ID, which drivers bind to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeviceId {
    pub vendor: u16,
    pub device: u16,
}

/// What kind of device a function is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClassCode {
    pub base: u8,
    pub sub: u8,
    pub interface: u8,
}

/// Configuration registers of one function.
///
/// Registers are bytes with a mask of the bits the guest may change, so accesses of any width and
/// alignment have a defined result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigSpace {
    registers: Vec<u8>,
    writable: Vec<u8>,
}

impl ConfigSpace {
    /// Creates a function with a type 0 header and neither BARs nor capabilities.
    pub fn endpoint(id: DeviceId, class: ClassCode) -> Self {
        let mut config = Self {
            registers: vec![0; CONFIG_SPACE_SIZE],
            writable: vec![0; CONFIG_SPACE_SIZE],
        };
        config.set(VENDOR_ID, id.vendor.to_le_bytes());
        config.set(DEVICE_ID, id.device.to_le_bytes());
        config.set(CLASS_CODE, [class.interface, class.sub, class.base]);
        let command = COMMAND_MEMORY_SPACE | COMMAND_BUS_MASTER;
        config.set_writable(COMMAND, command.to_le_bytes());
        config
    }

    fn set<const N: usize>(&mut self, offset: usize, value: [u8; N]) {
        self.registers[offset..offset + N].copy_from_slice(&value);
    }

    fn set_writable<const N: usize>(&mut self, offset: usize, mask: [u8; N]) {
        self.writable[offset..offset + N].copy_from_slice(&mask);
    }

    /// Reads `data.len()` bytes at `offset`. Bytes past the end read as all ones.
    pub fn read(&self, offset: u16, data: &mut [u8]) {
        for (byte, index) in data.iter_mut().zip(usize::from(offset)..) {
            *byte = self.registers.get(index).copied().unwrap_or(0xff);
        }
    }

    /// Writes `data` at `offset` on behalf of the guest, which changes only writable bits. Bytes
    /// past the end are ignored.
    pub fn write(&mut self, offset: u16, data: &[u8]) {
        let from = usize::from(offset);
        let registers = self.registers.iter_mut().zip(&self.writable).skip(from);
        for ((register, &writable), &byte) in registers.zip(data) {
            *register = merge(*register, byte, writable);
        }
    }
}

/// Returns `old` with the bits in `writable` taken from `new`.
const fn merge(old: u8, new: u8, writable: u8) -> u8 {
    (old & !writable) | (new & writable)
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::{COMMAND, CONFIG_SPACE_SIZE, ClassCode, ConfigSpace, DeviceId};

    fn function() -> ConfigSpace {
        let id = DeviceId {
            vendor: 0x1234,
            device: 0x5678,
        };
        let class = ClassCode {
            base: 0x01,
            sub: 0x02,
            interface: 0x03,
        };
        ConfigSpace::endpoint(id, class)
    }

    fn read<const N: usize>(config: &ConfigSpace, offset: u16) -> [u8; N] {
        let mut data = [0; N];
        config.read(offset, &mut data);
        data
    }

    #[test]
    fn the_header_identifies_the_function() {
        let config = function();
        assert_eq!(u32::from_le_bytes(read(&config, 0)), 0x5678_1234);
        assert_eq!(u32::from_le_bytes(read(&config, 8)), 0x0102_0300);
    }

    #[test]
    fn writes_reach_only_writable_bits() {
        let mut config = function();
        config.write(0, &[0xff; 8]);
        assert_eq!(u32::from_le_bytes(read(&config, 0)), 0x5678_1234);
        assert_eq!(u32::from_le_bytes(read(&config, 4)), 0x0000_0006);
        config.write(COMMAND as u16, &[0]);
        assert_eq!(u32::from_le_bytes(read(&config, 4)), 0);
    }

    #[test]
    fn accesses_across_the_end_are_cut_short() {
        let mut config = function();
        assert_eq!(read(&config, 0xffe), [0, 0, 0xff, 0xff]);
        assert_eq!(read(&config, u16::MAX), [0xff; 4]);
        config.write(0xffe, &[0xff; 4]);
        assert_eq!(config, function());
    }

    proptest! {
        #[test]
        fn any_write_changes_writable_bits_only(
            offset in any::<u16>(),
            data in prop::collection::vec(any::<u8>(), 0..=8),
        ) {
            let before = function();
            let mut after = before.clone();
            after.write(offset, &data);

            prop_assert_eq!(&after.writable, &before.writable);
            for i in 0..CONFIG_SPACE_SIZE {
                let changed = after.registers[i] ^ before.registers[i];
                prop_assert_eq!(changed & !before.writable[i], 0);
            }
        }
    }
}

#[cfg(kani)]
mod proofs {
    use super::merge;

    #[kani::proof]
    fn merge_takes_each_bit_from_the_right_side() {
        let (old, new, writable): (u8, u8, u8) = kani::any();
        let merged = merge(old, new, writable);
        assert_eq!(merged & writable, new & writable);
        assert_eq!(merged & !writable, old & !writable);
        assert_eq!(merge(merged, new, writable), merged);
    }
}

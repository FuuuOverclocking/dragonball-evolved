use primitive::{Blob, Gpa, GpaRange, MsiMessage};
use serde::{Deserialize, Serialize};

use crate::bar::{Bar, BarIndex};
use crate::config::{ClassCode, ConfigSpace, DeviceId};
use crate::express::{self, Role};
use crate::msix::{self, Msix, MsixLayout, MsixRegister};

/// Capability ID for what only a vendor defines.
const VENDOR_SPECIFIC_CAPABILITY: u8 = 0x09;

/// The registers of a function.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct FunctionState {
    config: Blob,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    msix_table: Option<Blob>,
}

/// A PCI function with a type 0 header: what every such device has in common.
///
/// The guest configures it through [`Self::write_config`] and [`Self::write_msix`]. What follows
/// from the configuration is not reported write by write. It is a function of the current registers
/// here and in the port above, so [`RootBus`](crate::RootBus) has it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Function {
    config: ConfigSpace,
    bars: Vec<Bar>,
    msix: Option<Msix>,
}

impl Function {
    /// Creates a function without BARs and interrupts.
    pub fn new(id: DeviceId, class: ClassCode) -> Self {
        Self {
            config: ConfigSpace::new(id, class),
            bars: Vec::new(),
            msix: None,
        }
    }

    /// Adds a BAR.
    ///
    /// # Panics
    ///
    /// If its registers are taken.
    pub fn with_bar(mut self, bar: Bar) -> Self {
        let taken = self
            .bars
            .iter()
            .fold(0, |taken, bar| taken | bar.registers());
        assert_eq!(taken & bar.registers(), 0, "BAR registers are taken");
        self.config.add_bar(bar);
        self.bars.push(bar);
        self
    }

    /// Adds MSI-X interrupts.
    ///
    /// # Panics
    ///
    /// If the BAR of `layout` was not added before or is too small, or if there is MSI-X already.
    pub fn with_msix(mut self, layout: MsixLayout) -> Self {
        assert!(self.msix.is_none(), "a function has MSI-X at most once");
        let bar = self.bars.iter().find(|bar| bar.index() == layout.bar());
        let bar = bar.expect("the BAR of the MSI-X table exists");
        assert!(layout.end() <= bar.size().get(), "the MSI-X table fits");

        let (body, writable) = layout.capability();
        let capability = self
            .config
            .add_capability(msix::CAPABILITY_ID, body, writable);
        self.msix = Some(Msix::new(layout, capability));
        self
    }

    /// Adds a vendor-specific capability, which the guest cannot change. `body` follows the two
    /// bytes every capability starts with, so its first byte is the length of the capability.
    ///
    /// # Panics
    ///
    /// If that length is wrong, or if there is no room for the capability.
    pub fn with_vendor_capability<const N: usize>(mut self, body: [u8; N]) -> Self {
        let len = body.first().copied().map(usize::from);
        assert_eq!(len, Some(2 + N), "the length covers the capability");
        self.config
            .add_capability(VENDOR_SPECIFIC_CAPABILITY, body, [0; N]);
        self
    }

    /// Tells the guest what the function is within the PCI Express topology.
    pub(crate) fn with_role(mut self, role: Role) -> Self {
        let (body, writable) = express::capability(role);
        self.config
            .add_capability(express::CAPABILITY_ID, body, writable);
        self
    }

    pub(crate) fn save(&self) -> FunctionState {
        FunctionState {
            config: self.config.save(),
            msix_table: self.msix.as_ref().map(Msix::save),
        }
    }

    /// Returns `None` if `saved` is of another function.
    pub(crate) fn with_saved(self, saved: &FunctionState) -> Option<Self> {
        let msix = match (self.msix, &saved.msix_table) {
            (Some(msix), Some(table)) => Some(msix.with_saved(table)?),
            (None, None) => None,
            _ => return None,
        };
        Some(Self {
            config: self.config.with_saved(&saved.config)?,
            bars: self.bars,
            msix,
        })
    }

    /// Returns the number of MSI-X vectors.
    pub fn msix_vectors(&self) -> u16 {
        self.msix
            .as_ref()
            .map_or(0, |msix| msix.layout().vectors().get())
    }

    /// Reads configuration registers. Bytes past the end read as all ones.
    pub fn read_config(&self, offset: u16, data: &mut [u8]) {
        self.config.read(offset, data);
    }

    /// Writes configuration registers on behalf of the guest, which changes only writable bits.
    pub fn write_config(&mut self, offset: u16, data: &[u8]) {
        self.config.write(offset, data);
    }

    /// Returns the BAR and the offset in it at which the function answers for `addr`, if it does.
    ///
    /// A BAR counts only if `is_passed` on by the bridges above from its start to its end. That
    /// leaves out a BAR which has no address yet, or which the guest is sizing.
    pub(crate) fn decode_memory(
        &self,
        is_passed: impl Fn(&GpaRange) -> bool,
        addr: Gpa,
    ) -> Option<(BarIndex, u64)> {
        self.bars.iter().find_map(|&bar| {
            let range = self.bar_range(&is_passed, bar)?;
            range
                .contains(addr)
                .then(|| (bar.index(), addr.raw() - range.start().raw()))
        })
    }

    /// Returns the address of `offset` in the BAR at `index`, if it counts, as for
    /// [`Self::decode_memory`]. Another BAR may be at the same address.
    pub(crate) fn locate(
        &self,
        is_passed: impl Fn(&GpaRange) -> bool,
        index: BarIndex,
        offset: u64,
    ) -> Option<Gpa> {
        let bar = self.bars.iter().find(|bar| bar.index() == index)?;
        let range = self.bar_range(is_passed, *bar)?;
        let addr = range.start().raw().checked_add(offset)?.into();
        range.contains(addr).then_some(addr)
    }

    /// Returns the addresses at which `bar` answers, if it does.
    fn bar_range(&self, is_passed: impl Fn(&GpaRange) -> bool, bar: Bar) -> Option<GpaRange> {
        let range = GpaRange::from_start_len(self.config.bar_address(bar), bar.size().get())?;
        (self.config.memory_enabled() && is_passed(&range)).then_some(range)
    }

    /// Reads the MSI-X structures, if that is what is at `offset` of `bar`. Returns whether it is.
    ///
    /// `is_raised` tells whether the function has raised a vector that was not delivered.
    pub fn read_msix(
        &self,
        bar: BarIndex,
        offset: u64,
        data: &mut [u8],
        is_raised: impl Fn(u16) -> bool,
    ) -> bool {
        let Some(msix) = &self.msix else {
            return false;
        };
        match msix.decode(bar, offset) {
            Some(MsixRegister::Table(offset)) => msix.read_table(offset, data),
            Some(MsixRegister::Pending(offset)) => msix.read_pending(offset, data, is_raised),
            None => return false,
        }
        true
    }

    /// Writes the MSI-X table, if that is what is at `offset` of `bar`. Returns whether the write
    /// was for the MSI-X structures; the pending bits ignore it.
    pub fn write_msix(&mut self, bar: BarIndex, offset: u64, data: &[u8]) -> bool {
        let Some(msix) = &mut self.msix else {
            return false;
        };
        match msix.decode(bar, offset) {
            Some(MsixRegister::Table(offset)) => msix.write_table(offset, data),
            Some(MsixRegister::Pending(_)) => {}
            None => return false,
        }
        true
    }

    /// Returns the vectors the function may send right now, with their messages.
    ///
    /// An MSI is a memory write, so without bus mastering there are none.
    pub(crate) fn deliverable_msis(&self) -> impl Iterator<Item = (u16, MsiMessage)> {
        self.msix
            .iter()
            .filter(|_| self.config.bus_master())
            .flat_map(|msix| msix.unmasked(self.config.get_u16(msix.control_offset())))
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU16;

    use primitive::{GpaRange, MsiMessage, Pow2};

    use super::Function;
    use crate::bar::{Bar, BarIndex, BarWidth};
    use crate::config::{ClassCode, DeviceId};
    use crate::msix::MsixLayout;

    const COMMAND: u16 = 0x04;
    const BAR0: u16 = 0x10;

    fn index(raw: u8) -> BarIndex {
        BarIndex::new(raw).unwrap()
    }

    fn plain() -> Function {
        let id = DeviceId {
            vendor: 0x1234,
            device: 0x5678,
            revision: 0x9a,
        };
        let class = ClassCode {
            base: 0x01,
            sub: 0x02,
            interface: 0x03,
        };
        Function::new(id, class)
    }

    fn with_bar(width: BarWidth, size: u64) -> Function {
        plain().with_bar(Bar::new(index(0), width, Pow2::new(size).unwrap()).unwrap())
    }

    fn read_u32(function: &Function, offset: u16) -> u32 {
        let mut data = [0; 4];
        function.read_config(offset, &mut data);
        u32::from_le_bytes(data)
    }

    fn window() -> GpaRange {
        GpaRange::new(0xc000_0000.into(), 0xdfff_ffff.into()).unwrap()
    }

    #[test]
    fn the_header_identifies_the_function_and_resists_writes() {
        let mut function = plain();
        function.write_config(0, &[0xff; 16]);
        assert_eq!(read_u32(&function, 0x00), 0x5678_1234);
        assert_eq!(read_u32(&function, 0x04), 0x0000_0006);
        assert_eq!(read_u32(&function, 0x08), 0x0102_039a);
    }

    #[test]
    fn writing_all_ones_to_a_bar_reveals_its_size() {
        let mut function = with_bar(BarWidth::Bits32, 0x4000);
        function.write_config(BAR0, &[0xff; 4]);
        assert_eq!(read_u32(&function, BAR0), 0xffff_c000);

        let mut function = with_bar(BarWidth::Bits64, 0x2_0000_0000);
        function.write_config(BAR0, &[0xff; 4]);
        function.write_config(BAR0 + 4, &[0xff; 4]);
        assert_eq!(read_u32(&function, BAR0), 0x0000_0004);
        assert_eq!(read_u32(&function, BAR0 + 4), 0xffff_fffe);
        // The next BAR does not exist.
        function.write_config(BAR0 + 8, &[0xff; 4]);
        assert_eq!(read_u32(&function, BAR0 + 8), 0);
    }

    #[test]
    fn a_bar_answers_only_when_enabled_and_inside_the_window() {
        let mut function = with_bar(BarWidth::Bits64, 0x4000);
        let decode = |function: &Function, addr: u64| {
            function.decode_memory(|range| window().contains_range(range), addr.into())
        };

        function.write_config(BAR0, &0xc000_8000_u32.to_le_bytes());
        assert_eq!(decode(&function, 0xc000_8010), None);
        function.write_config(COMMAND, &[0b10]);
        assert_eq!(decode(&function, 0xc000_7fff), None);
        assert_eq!(decode(&function, 0xc000_8010), Some((index(0), 0x10)));
        assert_eq!(decode(&function, 0xc000_bfff), Some((index(0), 0x3fff)));
        assert_eq!(decode(&function, 0xc000_c000), None);

        // Halfway through a move, or being sized, the address is outside.
        function.write_config(BAR0 + 4, &[1]);
        assert_eq!(decode(&function, 0x1_c000_8010), None);
        function.write_config(BAR0, &[0xff; 8]);
        assert_eq!(decode(&function, u64::MAX), None);
    }

    #[test]
    fn msix_is_the_first_capability() {
        let function = with_msix();
        assert_eq!(read_u32(&function, 0x04) >> 16, 1 << 4);
        assert_eq!(read_u32(&function, 0x34), 0x40);
        assert_eq!(read_u32(&function, 0x40), 0x0001_0011);
        assert_eq!(read_u32(&function, 0x44), 0x1000);
        assert_eq!(read_u32(&function, 0x48), 0x1800);
    }

    fn with_msix() -> Function {
        let vectors = NonZeroU16::new(2).unwrap();
        with_bar(BarWidth::Bits32, 0x2000)
            .with_msix(MsixLayout::new(vectors, index(0), 0x1000, 0x1800).unwrap())
    }

    #[test]
    fn a_vector_is_deliverable_only_if_nothing_holds_it_back() {
        let mut function = with_msix();
        let mut entry = [0; 16];
        entry[0..8].copy_from_slice(&0xfee0_1000_u64.to_le_bytes());
        entry[8..12].copy_from_slice(&0x41_u32.to_le_bytes());
        assert!(function.write_msix(index(0), 0x1010, &entry));

        let sent = |function: &Function| function.deliverable_msis().collect::<Vec<_>>();
        let message = MsiMessage {
            address: 0xfee0_1000,
            data: 0x41,
        };
        assert_eq!(sent(&function), []);
        function.write_config(COMMAND, &[0b100]);
        assert_eq!(sent(&function), []);
        function.write_config(0x43, &[0x80]);
        // The other vector is masked from the start.
        assert_eq!(sent(&function), [(1, message)]);

        function.write_config(0x43, &[0xc0]);
        assert_eq!(sent(&function), []);
        function.write_config(0x43, &[0x80]);
        assert!(function.write_msix(index(0), 0x101c, &[1]));
        assert_eq!(sent(&function), []);
    }

    #[test]
    fn msix_leaves_the_rest_of_its_bar_to_the_device() {
        let mut function = with_msix();
        assert!(!function.write_msix(index(0), 0xfff, &[0]));
        assert!(!function.read_msix(index(0), 0x1020, &mut [0], |_| true));
        assert!(function.write_msix(index(0), 0x1800, &[0xff]));

        let mut pending = [0; 8];
        assert!(function.read_msix(index(0), 0x1800, &mut pending, |vector| vector == 1));
        assert_eq!(pending, [0b10, 0, 0, 0, 0, 0, 0, 0]);
    }
}

use std::num::NonZeroU16;
use std::ops::Range;

use primitive::{Blob, MsiMessage};

use crate::bar::BarIndex;
use crate::registers::Registers;

pub(crate) const CAPABILITY_ID: u8 = 0x11;

/// Message Control bits (PCI Express Base Specification 7.7.2.2).
const CONTROL_FUNCTION_MASK: u16 = 1 << 14;
const CONTROL_ENABLE: u16 = 1 << 15;

/// Largest number of vectors a function can have.
const MAX_VECTORS: u16 = 2048;

// Layout of a table entry (7.7.2.6 to 7.7.2.9).
const ENTRY_SIZE: usize = 16;
const ENTRY_ADDRESS: usize = 0;
const ENTRY_DATA: usize = 8;
const ENTRY_CONTROL: usize = 12;
const ENTRY_CONTROL_MASK: u32 = 1;

/// Where a function has its MSI-X table and pending bits. Both are in the same BAR.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MsixLayout {
    vectors: NonZeroU16,
    bar: BarIndex,
    table: u32,
    pending: u32,
}

impl MsixLayout {
    /// Places the table at offset `table` of `bar`, and the pending bits at offset `pending`.
    ///
    /// Returns `None` if there are more than 2048 vectors, an offset is not a multiple of 8, or
    /// the two overlap.
    pub fn new(vectors: NonZeroU16, bar: BarIndex, table: u32, pending: u32) -> Option<Self> {
        let layout = Self {
            vectors,
            bar,
            table,
            pending,
        };
        let (a, b) = (layout.table_range(), layout.pending_range());
        let valid = vectors.get() <= MAX_VECTORS
            && table.is_multiple_of(8)
            && pending.is_multiple_of(8)
            && (a.end <= b.start || b.end <= a.start);
        valid.then_some(layout)
    }

    pub const fn vectors(&self) -> NonZeroU16 {
        self.vectors
    }

    pub const fn bar(&self) -> BarIndex {
        self.bar
    }

    fn table_range(&self) -> Range<u64> {
        let start = u64::from(self.table);
        start..start + u64::from(self.vectors.get()) * ENTRY_SIZE as u64
    }

    /// The pending bits come in units of 64.
    fn pending_range(&self) -> Range<u64> {
        let start = u64::from(self.pending);
        start..start + u64::from(self.vectors.get().div_ceil(64)) * 8
    }

    /// Returns the end of what the layout occupies in its BAR.
    pub(crate) fn end(&self) -> u64 {
        self.table_range().end.max(self.pending_range().end)
    }

    /// Returns the capability after its header, and the bits of it the guest may change.
    pub(crate) fn capability(&self) -> ([u8; 10], [u8; 10]) {
        let bar = u32::from(self.bar.raw());
        let mut body = [0; 10];
        body[0..2].copy_from_slice(&(self.vectors.get() - 1).to_le_bytes());
        body[2..6].copy_from_slice(&(self.table | bar).to_le_bytes());
        body[6..10].copy_from_slice(&(self.pending | bar).to_le_bytes());
        let mut writable = [0; 10];
        let control = CONTROL_FUNCTION_MASK | CONTROL_ENABLE;
        writable[0..2].copy_from_slice(&control.to_le_bytes());
        (body, writable)
    }
}

/// What an offset in a BAR with MSI-X structures refers to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MsixRegister {
    Table(usize),
    Pending(usize),
}

/// The MSI-X table of a function.
///
/// It does not keep pending bits: an interrupt that cannot be delivered stays with whoever raised
/// it, so only they know.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Msix {
    layout: MsixLayout,
    /// Offset of the capability in configuration space.
    capability: usize,
    table: Registers,
}

impl Msix {
    pub(crate) fn new(layout: MsixLayout, capability: usize) -> Self {
        let vectors = usize::from(layout.vectors.get());
        let mut table = Registers::new(vectors * ENTRY_SIZE);
        for entry in (0..vectors).map(|vector| vector * ENTRY_SIZE) {
            let address_bits = !0b11_u64;
            table.define(entry + ENTRY_ADDRESS, [0; 8], address_bits.to_le_bytes());
            table.define(entry + ENTRY_DATA, [0; 4], [0xff; 4]);
            let mask = ENTRY_CONTROL_MASK.to_le_bytes();
            table.define(entry + ENTRY_CONTROL, mask, mask);
        }
        Self {
            layout,
            capability,
            table,
        }
    }

    pub(crate) fn layout(&self) -> &MsixLayout {
        &self.layout
    }

    /// Returns the offset of Message Control in configuration space.
    pub(crate) fn control_offset(&self) -> usize {
        self.capability + 2
    }

    /// Returns what is at `offset` of `bar`, or `None` if it is not part of MSI-X.
    pub(crate) fn decode(&self, bar: BarIndex, offset: u64) -> Option<MsixRegister> {
        if bar != self.layout.bar {
            return None;
        }
        let within = |range: Range<u64>| {
            range
                .contains(&offset)
                .then(|| (offset - range.start) as usize)
        };
        within(self.layout.table_range())
            .map(MsixRegister::Table)
            .or_else(|| within(self.layout.pending_range()).map(MsixRegister::Pending))
    }

    pub(crate) fn read_table(&self, offset: usize, data: &mut [u8]) {
        self.table.read(offset, data);
    }

    pub(crate) fn write_table(&mut self, offset: usize, data: &[u8]) {
        self.table.write(offset, data);
    }

    /// Returns the table. Message Control is in configuration space.
    pub(crate) fn save(&self) -> Blob {
        self.table.save()
    }

    /// Returns `None` if `saved` is not a table like this one.
    pub(crate) fn with_saved(self, saved: &Blob) -> Option<Self> {
        Some(Self {
            table: self.table.with_saved(saved)?,
            ..self
        })
    }

    /// Reads pending bits, of which `is_pending` knows the ones below the number of vectors.
    pub(crate) fn read_pending(
        &self,
        offset: usize,
        data: &mut [u8],
        is_pending: impl Fn(u16) -> bool,
    ) {
        for (byte, index) in data.iter_mut().zip(offset..) {
            *byte = (0..8)
                .filter(|bit| {
                    u16::try_from(index * 8 + bit).is_ok_and(|vector| {
                        vector < self.layout.vectors.get() && is_pending(vector)
                    })
                })
                .fold(0, |byte, bit| byte | 1 << bit);
        }
    }

    /// Returns the vectors that are not masked, given the Message Control register.
    pub(crate) fn unmasked(&self, control: u16) -> impl Iterator<Item = (u16, MsiMessage)> {
        let enabled = control & (CONTROL_ENABLE | CONTROL_FUNCTION_MASK) == CONTROL_ENABLE;
        (0..self.layout.vectors.get())
            .filter(move |_| enabled)
            .filter_map(|vector| {
                let entry = usize::from(vector) * ENTRY_SIZE;
                let control = u32::from_le_bytes(self.table.get(entry + ENTRY_CONTROL));
                let message = MsiMessage {
                    address: u64::from_le_bytes(self.table.get(entry + ENTRY_ADDRESS)),
                    data: u32::from_le_bytes(self.table.get(entry + ENTRY_DATA)),
                };
                (control & ENTRY_CONTROL_MASK == 0).then_some((vector, message))
            })
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU16;

    use super::{Msix, MsixLayout, MsixRegister};
    use crate::bar::BarIndex;

    fn layout(vectors: u16, table: u32, pending: u32) -> Option<MsixLayout> {
        let bar = BarIndex::new(0).unwrap();
        MsixLayout::new(NonZeroU16::new(vectors).unwrap(), bar, table, pending)
    }

    #[test]
    fn the_layout_must_be_aligned_and_disjoint() {
        assert!(layout(2, 0, 32).is_some());
        assert!(layout(2, 0, 24).is_none());
        assert!(layout(2, 8, 0).is_some());
        assert!(layout(65, 8, 0).is_none());
        assert!(layout(2, 4, 64).is_none());
        assert!(layout(2049, 0, 0x1_0000).is_none());
    }

    #[test]
    fn decodes_the_table_and_the_pending_bits() {
        let msix = Msix::new(layout(2, 0x100, 0x200).unwrap(), 0x40);
        let bar = BarIndex::new(0).unwrap();
        assert_eq!(msix.decode(bar, 0xff), None);
        assert_eq!(msix.decode(bar, 0x100), Some(MsixRegister::Table(0)));
        assert_eq!(msix.decode(bar, 0x11f), Some(MsixRegister::Table(0x1f)));
        assert_eq!(msix.decode(bar, 0x120), None);
        assert_eq!(msix.decode(bar, 0x207), Some(MsixRegister::Pending(7)));
        assert_eq!(msix.decode(bar, 0x208), None);
        assert_eq!(msix.decode(BarIndex::new(1).unwrap(), 0x100), None);
    }

    #[test]
    fn pending_bits_past_the_last_vector_are_zero() {
        let msix = Msix::new(layout(10, 0, 0x100).unwrap(), 0x40);
        let mut data = [0xaa; 12];
        msix.read_pending(0, &mut data, |vector| vector != 1);
        assert_eq!(data, [0b1111_1101, 0b11, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    }
}

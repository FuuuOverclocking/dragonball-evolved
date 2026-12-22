use primitive::Pow2;

/// Number of 32-bit BAR registers in a type 0 header.
const BAR_COUNT: u8 = 6;

/// Which of its BARs a function is accessed through, by the first register the BAR occupies.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BarIndex(u8);

impl BarIndex {
    /// Returns `None` unless `raw < 6`.
    pub const fn new(raw: u8) -> Option<Self> {
        if raw < BAR_COUNT {
            Some(Self(raw))
        } else {
            None
        }
    }

    /// Returns the underlying integer value.
    pub const fn raw(self) -> u8 {
        self.0
    }
}

/// How many address bits a BAR has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BarWidth {
    Bits32,
    /// Also occupies the register after the first one.
    Bits64,
}

/// A window of non-prefetchable memory through which the guest accesses a function.
///
/// This is the shape of a BAR. The guest decides on the address, which is in configuration space.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Bar {
    index: BarIndex,
    width: BarWidth,
    size: Pow2,
}

impl Bar {
    /// Returns `None` if the registers cannot express the BAR: it must have at least 16 bytes, a
    /// 32-bit BAR at most 2 GiB, and a 64-bit BAR needs a second register.
    pub const fn new(index: BarIndex, width: BarWidth, size: Pow2) -> Option<Self> {
        let fits = match width {
            BarWidth::Bits32 => size.get() <= 1 << 31,
            BarWidth::Bits64 => index.0 + 1 < BAR_COUNT,
        };
        if size.get() >= 16 && fits {
            Some(Self { index, width, size })
        } else {
            None
        }
    }

    pub const fn index(&self) -> BarIndex {
        self.index
    }

    pub const fn width(&self) -> BarWidth {
        self.width
    }

    pub const fn size(&self) -> Pow2 {
        self.size
    }

    /// Returns the registers the BAR occupies, one bit each.
    pub(crate) const fn registers(&self) -> u8 {
        match self.width {
            BarWidth::Bits32 => 0b01 << self.index.0,
            BarWidth::Bits64 => 0b11 << self.index.0,
        }
    }
}

#[cfg(test)]
mod tests {
    use primitive::Pow2;

    use super::{Bar, BarIndex, BarWidth};

    #[test]
    fn rejects_bars_that_registers_cannot_express() {
        let bar = |index, width, size| {
            Bar::new(
                BarIndex::new(index).unwrap(),
                width,
                Pow2::new(size).unwrap(),
            )
        };
        assert!(BarIndex::new(6).is_none());
        assert!(bar(0, BarWidth::Bits32, 8).is_none());
        assert!(bar(0, BarWidth::Bits32, 1 << 31).is_some());
        assert!(bar(0, BarWidth::Bits32, 1 << 32).is_none());
        assert!(bar(5, BarWidth::Bits32, 16).is_some());
        assert!(bar(4, BarWidth::Bits64, 1 << 32).is_some());
        assert!(bar(5, BarWidth::Bits64, 16).is_none());
    }
}

use core::fmt::Debug;

use crate::gpa::Gpa;
use crate::pio::PioPort;

mod sealed {
    pub trait Sealed {}
}

/// Sealed trait for hardware address spaces that can form an [`AddrRange`](crate::AddrRange).
pub trait Address: sealed::Sealed + Copy + Ord + Debug {
    /// Minimum representable address in this space.
    const MIN: Self;
    /// Maximum representable address in this space.
    const MAX: Self;

    /// Converts the address to `u64` for range arithmetic.
    fn to_u64(self) -> u64;

    /// Converts a raw `u64` back into this address space, or `None` if out of bounds.
    fn from_u64(raw: u64) -> Option<Self>;
}

impl sealed::Sealed for Gpa {}

impl Address for Gpa {
    const MIN: Self = Self::new(0);
    const MAX: Self = Self::new(u64::MAX);

    fn to_u64(self) -> u64 {
        self.raw()
    }

    fn from_u64(raw: u64) -> Option<Self> {
        Some(Self::new(raw))
    }
}

impl sealed::Sealed for PioPort {}

impl Address for PioPort {
    const MIN: Self = Self::new(0);
    const MAX: Self = Self::new(u16::MAX);

    fn to_u64(self) -> u64 {
        u64::from(self.raw())
    }

    fn from_u64(raw: u64) -> Option<Self> {
        u16::try_from(raw).ok().map(Self::new)
    }
}

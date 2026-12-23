use core::fmt;
use core::num::NonZeroU64;

use serde::{Deserialize, Serialize};

/// Non-zero power-of-two size or alignment (e.g., host page size, backing page size, block size).
///
/// Production code must never hardcode a page size constant; instead, runtime-queried or
/// arch-provided values are wrapped in [`Pow2`] so alignment checks cannot divide by zero or
/// accept non-power-of-two granularities.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "u64", into = "u64")]
pub struct Pow2(NonZeroU64);

/// Error returned when a value is zero or not a power of two.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("invalid power-of-two value {0}: must be a non-zero power of two")]
pub struct InvalidPow2Error(pub u64);

impl Pow2 {
    /// Trivial alignment of `1` byte (2^0).
    pub const ONE: Self = Self(NonZeroU64::MIN);

    /// Constructs a [`Pow2`] if `value` is a non-zero power of two.
    pub const fn new(value: u64) -> Option<Self> {
        if !value.is_power_of_two() {
            return None;
        }
        match NonZeroU64::new(value) {
            Some(nz) => Some(Self(nz)),
            None => None,
        }
    }

    /// Returns the underlying `u64` value.
    pub const fn get(self) -> u64 {
        self.0.get()
    }

    /// Returns the underlying [`NonZeroU64`].
    pub const fn as_non_zero(self) -> NonZeroU64 {
        self.0
    }

    /// Returns `true` if `value` is an exact multiple of `self`.
    pub const fn is_aligned(self, value: u64) -> bool {
        (value & (self.0.get() - 1)) == 0
    }

    /// Rounds `value` down to the largest multiple of `self` less than or equal to `value`.
    pub const fn align_down(self, value: u64) -> u64 {
        value & !(self.0.get() - 1)
    }

    /// Rounds `value` up to the smallest multiple of `self` greater than or equal to `value`,
    /// returning `None` on `u64` overflow.
    pub const fn align_up(self, value: u64) -> Option<u64> {
        let mask = self.0.get() - 1;
        match value.checked_add(mask) {
            Some(aligned) => Some(aligned & !mask),
            None => None,
        }
    }
}

impl fmt::Display for Pow2 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl TryFrom<u64> for Pow2 {
    type Error = InvalidPow2Error;

    fn try_from(value: u64) -> Result<Self, Self::Error> {
        Self::new(value).ok_or(InvalidPow2Error(value))
    }
}

impl From<Pow2> for u64 {
    fn from(value: Pow2) -> Self {
        value.get()
    }
}

#[cfg(test)]
mod tests {
    use super::{InvalidPow2Error, Pow2};

    #[test]
    fn valid_and_invalid_values() {
        assert_eq!(Pow2::new(0), None);
        assert_eq!(Pow2::new(3), None);
        assert_eq!(Pow2::new(u64::MAX), None);

        assert_eq!(Pow2::ONE.get(), 1);
        assert!(Pow2::ONE.is_aligned(0));
        assert!(Pow2::ONE.is_aligned(u64::MAX));
        assert_eq!(Pow2::ONE.align_up(u64::MAX), Some(u64::MAX));

        let p = Pow2::new(4096).unwrap();
        assert_eq!(p.get(), 4096);
        assert_eq!(p.to_string(), "4096");
        assert!(p.is_aligned(0));
        assert!(p.is_aligned(4096));
        assert!(p.is_aligned(8192));
        assert!(!p.is_aligned(4097));
        assert_eq!(p.align_down(4095), 0);
        assert_eq!(p.align_down(4096), 4096);
        assert_eq!(p.align_down(u64::MAX), u64::MAX - 4095);
        assert_eq!(p.align_up(0), Some(0));
        assert_eq!(p.align_up(1), Some(4096));
        assert_eq!(p.align_up(4096), Some(4096));
        assert_eq!(p.align_up(4097), Some(8192));
        assert_eq!(p.align_up(u64::MAX - 4095), Some(u64::MAX - 4095));
        assert_eq!(p.align_up(u64::MAX - 4094), None);

        let top = Pow2::new(1 << 63).unwrap();
        assert!(top.is_aligned(1 << 63));
        assert!(!top.is_aligned((1 << 63) + 1));
        assert_eq!(top.align_up(0), Some(0));
        assert_eq!(top.align_up(1), Some(1 << 63));
        assert_eq!(top.align_up(1 << 63), Some(1 << 63));
        assert_eq!(top.align_up((1 << 63) + 1), None);
    }

    #[test]
    fn serde_roundtrip_and_rejection() {
        let p = Pow2::new(1 << 21).unwrap();
        let json = serde_json::to_string(&p).unwrap();
        assert_eq!(json, "2097152");
        let back: Pow2 = serde_json::from_str(&json).unwrap();
        assert_eq!(back, p);

        assert!(serde_json::from_str::<Pow2>("0").is_err());
        assert!(serde_json::from_str::<Pow2>("3000").is_err());
        assert_eq!(Pow2::try_from(6), Err(InvalidPow2Error(6)));
    }
}

#[cfg(kani)]
pub(crate) mod proofs {
    use super::Pow2;

    pub(crate) fn any_pow2() -> Pow2 {
        let shift: u32 = kani::any_where(|shift| *shift < u64::BITS);
        Pow2::new(1 << shift).unwrap()
    }

    #[kani::proof]
    fn new_accepts_exactly_the_powers_of_two() {
        let value: u64 = kani::any();
        assert_eq!(Pow2::new(value).is_some(), value.count_ones() == 1);
    }

    #[kani::proof]
    fn align_down_finds_the_multiple_before() {
        let align = any_pow2();
        let value: u64 = kani::any();
        let aligned = align.align_down(value);
        assert!(align.is_aligned(aligned));
        assert!(aligned <= value && value - aligned < align.get());
    }

    #[kani::proof]
    fn align_up_finds_the_next_multiple_or_none_exists() {
        let align = any_pow2();
        let value: u64 = kani::any();
        match align.align_up(value) {
            Some(aligned) => {
                assert!(align.is_aligned(aligned));
                assert!(aligned >= value && aligned - value < align.get());
            }
            None => {
                let candidate: u64 = kani::any_where(|c| *c >= value);
                assert!(!align.is_aligned(candidate));
            }
        }
    }
}

use core::fmt::Debug;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::address::Address;
use crate::gpa::Gpa;
use crate::pio::PioPort;

/// Closed, non-empty interval `[start, last]` in an [`Address`] space.
///
/// Invariant: `start <= last`, and `len()` fits in `u64`
/// (so `[0, u64::MAX]` is not representable for `Gpa`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(
    try_from = "RawAddrRange<A>",
    into = "RawAddrRange<A>",
    bound(
        serialize = "A: Address + Serialize",
        deserialize = "A: Address + DeserializeOwned"
    )
)]
pub struct AddrRange<A> {
    start: A,
    last: A,
}

/// Closed, non-empty range of guest physical addresses.
pub type GpaRange = AddrRange<Gpa>;

/// Closed, non-empty range of x86 I/O ports.
pub type PioRange = AddrRange<PioPort>;

#[derive(Serialize, Deserialize)]
struct RawAddrRange<A> {
    start: A,
    last: A,
}

/// Error returned when deserializing an invalid [`AddrRange`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid address range: start ({start:?}) > last ({last:?}) or length overflows u64")]
pub struct InvalidAddrRangeError<A: Debug> {
    start: A,
    last: A,
}

impl<A: Address> TryFrom<RawAddrRange<A>> for AddrRange<A> {
    type Error = InvalidAddrRangeError<A>;

    fn try_from(raw: RawAddrRange<A>) -> Result<Self, Self::Error> {
        Self::new(raw.start, raw.last).ok_or(InvalidAddrRangeError {
            start: raw.start,
            last: raw.last,
        })
    }
}

impl<A: Address> From<AddrRange<A>> for RawAddrRange<A> {
    fn from(range: AddrRange<A>) -> Self {
        Self {
            start: range.start,
            last: range.last,
        }
    }
}

#[expect(clippy::len_without_is_empty, reason = "AddrRange is never empty")]
impl<A: Address> AddrRange<A> {
    /// Constructs a closed range `[start, last]`.
    ///
    /// Returns `None` if `start > last` or if the range length overflows `u64`.
    pub fn new(start: A, last: A) -> Option<Self> {
        if start > last {
            return None;
        }
        (last.to_u64() - start.to_u64()).checked_add(1)?;
        Some(Self { start, last })
    }

    /// Constructs a range starting at `start` with `len` units (`[start, start + len - 1]`).
    ///
    /// Returns `None` if `len == 0` or if `start + len - 1` overflows the address space.
    pub fn from_start_len(start: A, len: u64) -> Option<Self> {
        if len == 0 {
            return None;
        }
        let last_u64 = start.to_u64().checked_add(len - 1)?;
        let last = A::from_u64(last_u64)?;
        Some(Self { start, last })
    }

    /// Returns the inclusive start address.
    pub fn start(&self) -> A {
        self.start
    }

    /// Returns the inclusive last address.
    pub fn last(&self) -> A {
        self.last
    }

    /// Returns the number of addresses covered by this range.
    pub fn len(&self) -> u64 {
        (self.last.to_u64() - self.start.to_u64()) + 1
    }

    /// Returns `true` if `addr` lies within `[start, last]`.
    pub fn contains(&self, addr: A) -> bool {
        self.start <= addr && addr <= self.last
    }

    /// Returns `true` if `other` is completely contained within `self`.
    pub fn contains_range(&self, other: &Self) -> bool {
        self.start <= other.start && other.last <= self.last
    }

    /// Returns `true` if `self` and `other` share at least one address.
    pub fn overlaps(&self, other: &Self) -> bool {
        self.start <= other.last && other.start <= self.last
    }
}

#[cfg(test)]
mod tests {
    use super::{AddrRange, GpaRange, PioRange};
    use crate::gpa::Gpa;
    use crate::pio::PioPort;

    #[test]
    fn constructors_and_edge_cases() {
        let single_max = GpaRange::from_start_len(Gpa::new(u64::MAX), 1).unwrap();
        assert_eq!(single_max.start(), Gpa::new(u64::MAX));
        assert_eq!(single_max.last(), Gpa::new(u64::MAX));
        assert_eq!(single_max.len(), 1);

        assert!(GpaRange::from_start_len(Gpa::new(0), 0).is_none());
        assert!(GpaRange::from_start_len(Gpa::new(u64::MAX), 2).is_none());
        assert!(GpaRange::new(Gpa::new(10), Gpa::new(9)).is_none());
        assert!(GpaRange::new(Gpa::new(0), Gpa::new(u64::MAX)).is_none());

        let full_pio = PioRange::new(PioPort::new(0), PioPort::new(u16::MAX)).unwrap();
        assert_eq!(full_pio.len(), 65536);
        assert!(PioRange::from_start_len(PioPort::new(1), 65536).is_none());
    }

    #[test]
    fn overlaps_and_contains() {
        let a = GpaRange::new(Gpa::new(10), Gpa::new(20)).unwrap();
        let b = GpaRange::new(Gpa::new(20), Gpa::new(30)).unwrap();
        let c = GpaRange::new(Gpa::new(21), Gpa::new(30)).unwrap();
        let inner = GpaRange::new(Gpa::new(12), Gpa::new(18)).unwrap();

        assert!(a.contains(Gpa::new(10)));
        assert!(a.contains(Gpa::new(20)));
        assert!(!a.contains(Gpa::new(21)));
        assert!(a.contains_range(&inner));
        assert!(!inner.contains_range(&a));
        assert!(a.overlaps(&b));
        assert!(b.overlaps(&a));
        assert!(!a.overlaps(&c));
        assert!(!c.overlaps(&a));
    }

    #[test]
    fn serde_rejects_inverted_and_overflowing_ranges() {
        let valid = PioRange::new(PioPort::new(0x3f8), PioPort::new(0x3ff)).unwrap();
        let json = serde_json::to_string(&valid).unwrap();
        let roundtrip: PioRange = serde_json::from_str(&json).unwrap();
        assert_eq!(roundtrip, valid);

        assert!(serde_json::from_str::<AddrRange<PioPort>>(r#"{"start":5,"last":3}"#).is_err());
        let max = u64::MAX;
        assert!(
            serde_json::from_str::<GpaRange>(&format!(r#"{{"start":0,"last":{max}}}"#)).is_err()
        );
    }
}

use core::fmt::Debug;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::address::Address;
use crate::gpa::Gpa;
use crate::pio::PioPort;
use crate::pow2::Pow2;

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

    /// Returns the highest range of `len` addresses within this one that starts at a multiple of
    /// `align`, or `None` if there is none.
    pub fn last_fit(&self, len: u64, align: Pow2) -> Option<Self> {
        let highest = self.last.to_u64().checked_sub(len.checked_sub(1)?)?;
        let start = A::from_u64(align.align_down(highest))?;
        if start < self.start {
            return None;
        }
        Self::from_start_len(start, len)
    }
}

#[cfg(test)]
mod tests {
    use super::{AddrRange, GpaRange, PioRange};
    use crate::pio::PioPort;
    use crate::pow2::Pow2;

    #[test]
    fn constructors_and_edge_cases() {
        let single_max = GpaRange::from_start_len(u64::MAX.into(), 1).unwrap();
        assert_eq!(single_max.start(), u64::MAX.into());
        assert_eq!(single_max.last(), u64::MAX.into());
        assert_eq!(single_max.len(), 1);

        assert!(GpaRange::from_start_len(0.into(), 0).is_none());
        assert!(GpaRange::from_start_len(u64::MAX.into(), 2).is_none());
        assert!(GpaRange::new(10.into(), 9.into()).is_none());
        assert!(GpaRange::new(0.into(), u64::MAX.into()).is_none());

        let full_pio = PioRange::new(PioPort::new(0), PioPort::new(u16::MAX)).unwrap();
        assert_eq!(full_pio.len(), 65536);
        assert!(PioRange::from_start_len(PioPort::new(1), 65536).is_none());
    }

    #[test]
    fn overlaps_and_contains() {
        let a = GpaRange::new(10.into(), 20.into()).unwrap();
        let b = GpaRange::new(20.into(), 30.into()).unwrap();
        let c = GpaRange::new(21.into(), 30.into()).unwrap();
        let inner = GpaRange::new(12.into(), 18.into()).unwrap();

        assert!(a.contains(10.into()));
        assert!(a.contains(20.into()));
        assert!(!a.contains(21.into()));
        assert!(a.contains_range(&inner));
        assert!(!inner.contains_range(&a));
        assert!(a.overlaps(&b));
        assert!(b.overlaps(&a));
        assert!(!a.overlaps(&c));
        assert!(!c.overlaps(&a));
    }

    #[test]
    fn the_last_fit_ends_as_close_to_the_end_as_its_alignment_allows() {
        let page = Pow2::new(0x1000).unwrap();
        let range = GpaRange::new(0x1800.into(), 0x4fff.into()).unwrap();
        let fit = |len| range.last_fit(len, page).map(|fit| fit.start().raw());
        assert_eq!(fit(0), None);
        assert_eq!(fit(1), Some(0x4000));
        assert_eq!(fit(0x1000), Some(0x4000));
        assert_eq!(fit(0x1001), Some(0x3000));
        assert_eq!(fit(0x3000), Some(0x2000));
        // There is room, but not at a page.
        assert_eq!(fit(0x3001), None);
        assert_eq!(fit(u64::MAX), None);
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

#[cfg(kani)]
pub(crate) mod proofs {
    use super::{AddrRange, GpaRange, PioRange};
    use crate::address::Address;
    use crate::gpa::Gpa;
    use crate::pio::PioPort;
    use crate::pow2::proofs::any_pow2;

    pub(crate) fn any_addr<A: Address>() -> A {
        let raw = kani::any_where(|raw| *raw <= A::MAX.to_u64());
        A::from_u64(raw).unwrap()
    }

    pub(crate) fn any_range<A: Address>() -> AddrRange<A> {
        let range = AddrRange::new(any_addr(), any_addr());
        kani::assume(range.is_some());
        range.unwrap()
    }

    fn check_constructors<A: Address>() {
        let start: A = any_addr();
        let last: A = any_addr();
        let whole_u64 = start.to_u64() == 0 && last.to_u64() == u64::MAX;
        let range = AddrRange::new(start, last);
        assert_eq!(range.is_some(), start <= last && !whole_u64);
        if let Some(range) = range {
            assert!(AddrRange::from_start_len(start, range.len()) == Some(range));
        }

        let len: u64 = kani::any();
        let fits = len != 0 && len - 1 <= A::MAX.to_u64() - start.to_u64();
        let range = AddrRange::from_start_len(start, len);
        assert_eq!(range.is_some(), fits);
        if let Some(range) = range {
            assert!(range.start() == start && range.len() == len);
        }
    }

    #[kani::proof]
    fn constructors_agree_and_reject_exactly_what_does_not_fit() {
        check_constructors::<Gpa>();
        check_constructors::<PioPort>();
    }

    #[kani::proof]
    fn ranges_overlap_exactly_if_they_share_an_address() {
        let a: GpaRange = any_range();
        let b: GpaRange = any_range();
        assert_eq!(a.overlaps(&b), b.overlaps(&a));
        if a.overlaps(&b) {
            let shared = a.start().max(b.start());
            assert!(a.contains(shared) && b.contains(shared));
        } else {
            let addr: Gpa = any_addr();
            assert!(!(a.contains(addr) && b.contains(addr)));
        }
    }

    fn check_last_fit<A: Address>() {
        let range: AddrRange<A> = any_range();
        let len: u64 = kani::any();
        let align = any_pow2();
        let found = range.last_fit(len, align);
        if let Some(found) = found {
            assert!(range.contains_range(&found) && found.len() == len);
            assert!(align.is_aligned(found.start().to_u64()));
        }
        // No other place is higher, and if there is one at all, one is found.
        if let Some(other) = AddrRange::from_start_len(any_addr(), len)
            && range.contains_range(&other)
            && align.is_aligned(other.start().to_u64())
        {
            assert!(found.is_some_and(|found| found.start() >= other.start()));
        }
    }

    #[kani::proof]
    fn the_last_fit_is_exact() {
        check_last_fit::<Gpa>();
        check_last_fit::<PioPort>();
    }

    #[kani::proof]
    fn a_contained_range_holds_no_address_outside() {
        let a: PioRange = any_range();
        let b: PioRange = any_range();
        let addr: PioPort = any_addr();
        if a.contains_range(&b) && b.contains(addr) {
            assert!(a.contains(addr));
        }
    }
}

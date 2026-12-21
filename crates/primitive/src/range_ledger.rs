use std::collections::BTreeMap;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::address::Address;
use crate::pow2::Pow2;
use crate::range::AddrRange;

/// Errors returned by [`RangeLedger`] operations.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RangeLedgerError<A: Address> {
    /// Requested range overlaps an existing reservation.
    #[error("range {requested:?} overlaps existing range {existing:?}")]
    Overlap {
        requested: AddrRange<A>,
        existing: AddrRange<A>,
    },
    /// No contiguous aligned gap of the requested length exists inside the window.
    #[error("no space in {window:?} for length {len} with alignment {align}")]
    NoSpace {
        window: AddrRange<A>,
        len: u64,
        align: Pow2,
    },
    /// Allocation length was zero.
    #[error("allocation length must be non-zero")]
    ZeroLength,
    /// Exact range to release was not found in the ledger.
    #[error("range {0:?} is not reserved")]
    NotFound(AddrRange<A>),
}

/// Immutable, replayable ledger of non-overlapping address ranges mapped to owners.
///
/// `K` is chosen by the caller so `primitive` remains decoupled from device or VM types.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    try_from = "RawRangeLedger<A, K>",
    into = "RawRangeLedger<A, K>",
    bound(
        serialize = "A: Address + Serialize, K: Clone + Eq + Serialize",
        deserialize = "A: Address + DeserializeOwned, K: Clone + Eq + DeserializeOwned"
    )
)]
pub struct RangeLedger<A: Ord, K> {
    entries: BTreeMap<A, (A, K)>,
}

#[derive(Serialize, Deserialize)]
#[serde(bound(
    serialize = "A: Address + Serialize, K: Serialize",
    deserialize = "A: Address + DeserializeOwned, K: DeserializeOwned"
))]
struct RawRangeLedger<A, K>(Vec<(AddrRange<A>, K)>);

impl<A: Address, K: Clone + Eq> TryFrom<RawRangeLedger<A, K>> for RangeLedger<A, K> {
    type Error = RangeLedgerError<A>;

    fn try_from(raw: RawRangeLedger<A, K>) -> Result<Self, Self::Error> {
        Self::replay(raw.0)
    }
}

impl<A: Address, K: Clone + Eq> From<RangeLedger<A, K>> for RawRangeLedger<A, K> {
    fn from(ledger: RangeLedger<A, K>) -> Self {
        Self(
            ledger
                .records()
                .map(|(range, owner)| (range, owner.clone()))
                .collect(),
        )
    }
}

impl<A: Address, K> Default for RangeLedger<A, K> {
    fn default() -> Self {
        Self::new()
    }
}

impl<A: Address, K> RangeLedger<A, K> {
    /// Creates an empty range ledger.
    pub fn new() -> Self {
        Self {
            entries: BTreeMap::new(),
        }
    }

    /// Returns an iterator over all reserved `(range, owner)` pairs in ascending start order.
    pub fn records(&self) -> impl Iterator<Item = (AddrRange<A>, &K)> {
        self.entries.iter().map(|(&start, (last, owner))| {
            (
                AddrRange::new(start, *last).expect("stored range satisfies invariant"),
                owner,
            )
        })
    }
}

impl<A: Address, K: Clone + Eq> RangeLedger<A, K> {
    /// Reserves an exact non-overlapping range for `owner`.
    pub fn reserve_exact(
        &self,
        range: AddrRange<A>,
        owner: K,
    ) -> Result<Self, RangeLedgerError<A>> {
        // Because stored ranges are disjoint and sorted by start, the entry with the
        // greatest start <= range.last() is the only one that can reach into `range`.
        if let Some((&existing_start, &(existing_last, _))) =
            self.entries.range(..=range.last()).next_back()
            && existing_last >= range.start()
        {
            return Err(RangeLedgerError::Overlap {
                requested: range,
                existing: AddrRange::new(existing_start, existing_last)
                    .expect("stored range satisfies invariant"),
            });
        }

        let mut entries = self.entries.clone();
        entries.insert(range.start(), (range.last(), owner));
        Ok(Self { entries })
    }

    /// Deterministic first-fit allocation: finds the lowest `align`-aligned range of `len`
    /// inside `window` that does not overlap any existing reservation.
    pub fn allocate(
        &self,
        window: AddrRange<A>,
        len: u64,
        align: Pow2,
        owner: K,
    ) -> Result<(Self, AddrRange<A>), RangeLedgerError<A>> {
        if len == 0 {
            return Err(RangeLedgerError::ZeroLength);
        }

        // Only the last range that starts before the window can reach into it from below.
        let below = self.entries.range(..window.start()).next_back();
        let inside = self.entries.range(window.start()..=window.last());
        let taken = below
            .into_iter()
            .chain(inside)
            .map(|(&start, &(last, _))| (start, last));
        let allocated = first_fit(taken, window, len, align).ok_or(RangeLedgerError::NoSpace {
            window,
            len,
            align,
        })?;
        let mut entries = self.entries.clone();
        entries.insert(allocated.start(), (allocated.last(), owner));
        Ok((Self { entries }, allocated))
    }

    /// Releases an exact previously-reserved range, returning the updated ledger and owner.
    pub fn release(&self, range: AddrRange<A>) -> Result<(Self, K), RangeLedgerError<A>> {
        let Some((last, _)) = self.entries.get(&range.start()) else {
            return Err(RangeLedgerError::NotFound(range));
        };
        if *last != range.last() {
            return Err(RangeLedgerError::NotFound(range));
        }

        let mut entries = self.entries.clone();
        let (_, owner) = entries
            .remove(&range.start())
            .expect("entry was just verified present");
        Ok((Self { entries }, owner))
    }

    /// Rebuilds a ledger from recorded reservations via `reserve_exact` only (never `allocate`).
    pub fn replay(
        records: impl IntoIterator<Item = (AddrRange<A>, K)>,
    ) -> Result<Self, RangeLedgerError<A>> {
        let mut ledger = Self::new();
        for (range, owner) in records {
            ledger = ledger.reserve_exact(range, owner)?;
        }
        Ok(ledger)
    }
}

/// Returns the lowest `align`-aligned range of `len` addresses in `window` that overlaps none of
/// `taken`, which are the `(start, last)` of disjoint ranges in ascending order.
fn first_fit<A: Address>(
    taken: impl IntoIterator<Item = (A, A)>,
    window: AddrRange<A>,
    len: u64,
    align: Pow2,
) -> Option<AddrRange<A>> {
    let window_last = window.last().to_u64();
    let mut cursor = window.start().to_u64();
    for (start, last) in taken {
        if start.to_u64() > cursor
            && let Some(found) = try_fit_gap(cursor, start.to_u64() - 1, len, align)
        {
            return Some(found);
        }
        if last.to_u64() >= window_last {
            return None;
        }
        cursor = cursor.max(last.to_u64() + 1);
    }
    try_fit_gap(cursor, window_last, len, align)
}

fn try_fit_gap<A: Address>(
    gap_start: u64,
    gap_last: u64,
    len: u64,
    align: Pow2,
) -> Option<AddrRange<A>> {
    let start_u64 = align.align_up(gap_start)?;
    if start_u64 > gap_last {
        return None;
    }
    let last_u64 = start_u64.checked_add(len - 1)?;
    if last_u64 > gap_last {
        return None;
    }
    let start = A::from_u64(start_u64)?;
    AddrRange::from_start_len(start, len)
}

#[cfg(test)]
mod tests {
    use proptest::collection::vec;
    use proptest::strategy::{Just, Strategy};
    use proptest::{prop_assert, prop_assert_eq, prop_oneof, proptest};

    use super::{RangeLedger, RangeLedgerError};
    use crate::gpa::Gpa;
    use crate::pio::PioPort;
    use crate::pow2::Pow2;
    use crate::range::{GpaRange, PioRange};

    #[derive(Debug, Clone)]
    enum Op {
        Reserve { start: u16, len: u16, owner: u8 },
        Allocate { len: u16, align_pow: u8, owner: u8 },
        Release { idx: usize },
    }

    fn op_strategy() -> impl Strategy<Value = Op> {
        prop_oneof![
            (0u16..=255, 1u16..=32, 0u8..=15).prop_map(|(start, len, owner)| Op::Reserve {
                start,
                len,
                owner,
            }),
            (1u16..=32, 0u8..=4, 0u8..=15).prop_map(|(len, align_pow, owner)| Op::Allocate {
                len,
                align_pow,
                owner,
            }),
            (0usize..32).prop_map(|idx| Op::Release { idx }),
        ]
    }

    #[test]
    fn boundary_and_error_cases() {
        let empty = RangeLedger::<Gpa, u8>::new();
        let win = GpaRange::new((u64::MAX - 10).into(), u64::MAX.into()).unwrap();

        assert_eq!(
            empty.allocate(win, 0, Pow2::ONE, 1),
            Err(RangeLedgerError::ZeroLength)
        );

        let high_win = GpaRange::new((u64::MAX - 1).into(), u64::MAX.into()).unwrap();
        assert!(matches!(
            empty.allocate(high_win, 1, Pow2::new(4).unwrap(), 1),
            Err(RangeLedgerError::NoSpace { .. })
        ));

        let (l1, allocated) = empty.allocate(win, 1, Pow2::ONE, 7).unwrap();
        assert_eq!(
            allocated,
            GpaRange::from_start_len((u64::MAX - 10).into(), 1).unwrap()
        );
        assert_eq!(l1.release(win), Err(RangeLedgerError::NotFound(win)));
        let (l2, owner) = l1.release(allocated).unwrap();
        assert_eq!(owner, 7);
        assert_eq!(l2, empty);

        let r1 = GpaRange::from_start_len(10.into(), 10).unwrap();
        let r2 = GpaRange::from_start_len(15.into(), 5).unwrap();
        let l = empty.reserve_exact(r1, 1).unwrap();
        assert_eq!(
            l.reserve_exact(r2, 2),
            Err(RangeLedgerError::Overlap {
                requested: r2,
                existing: r1,
            })
        );
    }

    #[test]
    fn serde_rejects_overlapping_records() {
        let r1 = PioRange::from_start_len(PioPort::new(10), 10).unwrap();
        let r2 = PioRange::from_start_len(PioPort::new(15), 4).unwrap();
        let payload = serde_json::to_string(&vec![(r1, 1u8), (r2, 2u8)]).unwrap();
        assert!(serde_json::from_str::<RangeLedger<PioPort, u8>>(&payload).is_err());
    }

    proptest! {
        #[test]
        fn range_ledger_invariants(ops in vec(op_strategy(), 0..64)) {
            let window = PioRange::new(PioPort::new(0), PioPort::new(255)).unwrap();
            let mut ledger = RangeLedger::<PioPort, u8>::new();

            for op in ops {
                match op {
                    Op::Reserve { start, len, owner } => {
                        if let Some(range) = PioRange::from_start_len(PioPort::new(start), u64::from(len))
                            && window.contains_range(&range)
                        {
                            let before = ledger.clone();
                            if let Ok(next) = ledger.reserve_exact(range, owner) {
                                let (restored, got_owner) = next.release(range).unwrap();
                                prop_assert_eq!(got_owner, owner);
                                prop_assert_eq!(restored, before);
                                ledger = next;
                            }
                        }
                    }
                    Op::Allocate { len, align_pow, owner } => {
                        let align = Pow2::new(1u64 << align_pow).unwrap();
                        let first = ledger.allocate(window, u64::from(len), align, owner);
                        let second = ledger.allocate(window, u64::from(len), align, owner);
                        prop_assert_eq!(&first, &second);
                        if let Ok((next, range)) = first {
                            prop_assert!(window.contains_range(&range));
                            prop_assert!(align.is_aligned(u64::from(range.start().raw())));
                            prop_assert_eq!(range.len(), u64::from(len));
                            ledger = next;
                        }
                    }
                    Op::Release { idx } => {
                        let current: Vec<_> = ledger.records().map(|(r, _)| r).collect();
                        if !current.is_empty() {
                            let target = current[idx % current.len()];
                            let (next, _) = ledger.release(target).unwrap();
                            ledger = next;
                        }
                    }
                }
            }

            let records: Vec<_> = ledger.records().map(|(r, k)| (r, *k)).collect();
            for pair in records.windows(2) {
                prop_assert!(pair[0].0.last() < pair[1].0.start());
                prop_assert!(!pair[0].0.overlaps(&pair[1].0));
            }

            let replayed = RangeLedger::replay(records.clone()).unwrap();
            prop_assert_eq!(&replayed, &ledger);

            let json = serde_json::to_string(&ledger).unwrap();
            let from_json: RangeLedger<PioPort, u8> = serde_json::from_str(&json).unwrap();
            prop_assert_eq!(&from_json, &ledger);
        }

        #[test]
        fn range_ledger_replay_is_order_independent(
            records_and_perm in vec((0u16..=255, 1u16..=16, 0u8..=7), 0..32)
                .prop_flat_map(|specs| {
                    let mut ledger = RangeLedger::<PioPort, u8>::new();
                    for (start, len, owner) in specs {
                        if let Some(range) = PioRange::from_start_len(PioPort::new(start), u64::from(len))
                            && let Ok(next) = ledger.reserve_exact(range, owner)
                        {
                            ledger = next;
                        }
                    }
                    let records: Vec<_> = ledger.records().map(|(r, k)| (r, *k)).collect();
                    (Just(ledger), Just(records.clone()).prop_shuffle())
                })
        ) {
            let (expected, shuffled) = records_and_perm;
            let replayed = RangeLedger::replay(shuffled).unwrap();
            prop_assert_eq!(replayed, expected);
        }
    }
}

#[cfg(kani)]
mod proofs {
    use super::{first_fit, try_fit_gap};
    use crate::address::Address;
    use crate::gpa::Gpa;
    use crate::pio::PioPort;
    use crate::pow2::proofs::any_pow2;
    use crate::range::AddrRange;
    use crate::range::proofs::{any_addr, any_range};

    /// The gap search returns the lowest aligned range that fits, and `None` only if none does.
    fn check_try_fit_gap<A: Address>() {
        let gap_start = any_addr::<A>().to_u64();
        let gap_last = any_addr::<A>().to_u64();
        kani::assume(gap_start <= gap_last);
        let len: u64 = kani::any_where(|len| *len != 0);
        let align = any_pow2();
        let found = try_fit_gap::<A>(gap_start, gap_last, len, align);

        if let Some(range) = found {
            assert!(range.start().to_u64() >= gap_start && range.last().to_u64() <= gap_last);
            assert!(align.is_aligned(range.start().to_u64()));
            assert_eq!(range.len(), len);
        }
        let other: u64 = kani::any();
        if other >= gap_start
            && other <= gap_last
            && len - 1 <= gap_last - other
            && align.is_aligned(other)
        {
            assert!(found.is_some_and(|range| range.start().to_u64() <= other));
        }
    }

    #[kani::proof]
    fn gap_search_is_exact_for_gpa() {
        check_try_fit_gap::<Gpa>();
    }

    #[kani::proof]
    fn gap_search_is_exact_for_pio() {
        check_try_fit_gap::<PioPort>();
    }

    /// `N` disjoint ranges in ascending order.
    fn any_taken<const N: usize>() -> [AddrRange<Gpa>; N] {
        let taken: [AddrRange<Gpa>; N] = core::array::from_fn(|_| any_range());
        kani::assume(taken.is_sorted_by(|a, b| a.last() < b.start()));
        taken
    }

    /// First fit returns the lowest aligned range in the window that is free, and `None` only if
    /// there is none.
    fn check_first_fit<const N: usize>() {
        let taken = any_taken::<N>();
        let window: AddrRange<Gpa> = any_range();
        // What `allocate` passes: the ranges that start in the window, and one that starts below.
        kani::assume(taken.iter().all(|range| range.start() <= window.last()));
        kani::assume(
            taken
                .iter()
                .skip(1)
                .all(|range| range.start() >= window.start()),
        );
        let len: u64 = kani::any_where(|len| *len != 0);
        let align = any_pow2();
        let found = first_fit(taken.map(|r| (r.start(), r.last())), window, len, align);

        let fits = |range: &AddrRange<Gpa>| {
            window.contains_range(range)
                && align.is_aligned(range.start().raw())
                && range.len() == len
                && taken.iter().all(|other| !other.overlaps(range))
        };
        assert!(found.is_none_or(|range| fits(&range)));
        let other = any_range();
        if fits(&other) {
            assert!(found.is_some_and(|range| range.start() <= other.start()));
        }
    }

    #[kani::proof]
    #[kani::unwind(5)]
    fn first_fit_is_exact_among_up_to_three_ranges() {
        check_first_fit::<0>();
        check_first_fit::<1>();
        check_first_fit::<2>();
        check_first_fit::<3>();
    }
}

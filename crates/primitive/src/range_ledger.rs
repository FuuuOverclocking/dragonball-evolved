use std::collections::BTreeMap;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::address::Address;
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
        align: u64,
    },
    /// Alignment was zero or not a power of two.
    #[error("invalid alignment {0}: must be a non-zero power of two")]
    InvalidAlign(u64),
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
        align: u64,
        owner: K,
    ) -> Result<(Self, AddrRange<A>), RangeLedgerError<A>> {
        if len == 0 {
            return Err(RangeLedgerError::ZeroLength);
        }
        if !align.is_power_of_two() {
            return Err(RangeLedgerError::InvalidAlign(align));
        }

        let win_start = window.start().to_u64();
        let win_last = window.last().to_u64();
        let mut cursor = win_start;

        if let Some((_, &(prev_last, _))) = self.entries.range(..window.start()).next_back() {
            let prev_last_u64 = prev_last.to_u64();
            if prev_last_u64 >= win_last {
                return Err(RangeLedgerError::NoSpace { window, len, align });
            }
            if prev_last_u64 >= cursor {
                cursor = prev_last_u64 + 1;
            }
        }

        let mut found = None;
        for (&entry_start, &(entry_last, _)) in self.entries.range(window.start()..=window.last()) {
            let entry_start_u64 = entry_start.to_u64();
            let entry_last_u64 = entry_last.to_u64();

            if entry_start_u64 > cursor
                && let Some(candidate) = try_fit_gap(cursor, entry_start_u64 - 1, len, align)
            {
                found = Some(candidate);
                break;
            }
            if entry_last_u64 >= win_last {
                return Err(RangeLedgerError::NoSpace { window, len, align });
            }
            cursor = entry_last_u64 + 1;
        }

        if found.is_none() && cursor <= win_last {
            found = try_fit_gap(cursor, win_last, len, align);
        }

        let allocated = found.ok_or(RangeLedgerError::NoSpace { window, len, align })?;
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

fn align_up(addr: u64, align: u64) -> Option<u64> {
    let mask = align - 1;
    addr.checked_add(mask).map(|aligned| aligned & !mask)
}

fn try_fit_gap<A: Address>(
    gap_start: u64,
    gap_last: u64,
    len: u64,
    align: u64,
) -> Option<AddrRange<A>> {
    let start_u64 = align_up(gap_start, align)?;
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
        let win = GpaRange::new(Gpa::new(u64::MAX - 10), Gpa::new(u64::MAX)).unwrap();

        assert_eq!(
            empty.allocate(win, 0, 1, 1),
            Err(RangeLedgerError::ZeroLength)
        );
        assert_eq!(
            empty.allocate(win, 1, 3, 1),
            Err(RangeLedgerError::InvalidAlign(3))
        );

        let high_win = GpaRange::new(Gpa::new(u64::MAX - 1), Gpa::new(u64::MAX)).unwrap();
        assert!(matches!(
            empty.allocate(high_win, 1, 4, 1),
            Err(RangeLedgerError::NoSpace { .. })
        ));

        let (l1, allocated) = empty.allocate(win, 1, 1, 7).unwrap();
        assert_eq!(
            allocated,
            GpaRange::from_start_len(Gpa::new(u64::MAX - 10), 1).unwrap()
        );
        assert_eq!(l1.release(win), Err(RangeLedgerError::NotFound(win)));
        let (l2, owner) = l1.release(allocated).unwrap();
        assert_eq!(owner, 7);
        assert_eq!(l2, empty);

        let r1 = GpaRange::from_start_len(Gpa::new(10), 10).unwrap();
        let r2 = GpaRange::from_start_len(Gpa::new(15), 5).unwrap();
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
                        let align = 1u64 << align_pow;
                        let first = ledger.allocate(window, u64::from(len), align, owner);
                        let second = ledger.allocate(window, u64::from(len), align, owner);
                        prop_assert_eq!(&first, &second);
                        if let Ok((next, range)) = first {
                            prop_assert!(window.contains_range(&range));
                            prop_assert_eq!(u64::from(range.start().raw()) % align, 0);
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

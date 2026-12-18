use core::fmt::Debug;
use std::collections::BTreeMap;
use std::ops::RangeInclusive;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::id::{BackingId, MemslotId, RegionId, VcpuId};
use crate::irq::Gsi;

mod sealed {
    pub trait Sealed {}
}

/// Sealed trait for discrete integer resource identifiers managed by [`IdLedger`].
pub trait Id: sealed::Sealed + Copy + Ord + Debug {
    /// Maximum representable ID in this space.
    const MAX: Self;

    /// Converts the ID to `u64` for sequential search.
    fn to_u64(self) -> u64;

    /// Converts a raw `u64` back into this ID space, or `None` if out of bounds.
    fn from_u64(raw: u64) -> Option<Self>;
}

impl sealed::Sealed for MemslotId {}

impl Id for MemslotId {
    const MAX: Self = Self::new(u16::MAX);

    fn to_u64(self) -> u64 {
        u64::from(self.raw())
    }

    fn from_u64(raw: u64) -> Option<Self> {
        u16::try_from(raw).ok().map(Self::new)
    }
}

impl sealed::Sealed for Gsi {}

impl Id for Gsi {
    const MAX: Self = Self::new(u32::MAX);

    fn to_u64(self) -> u64 {
        u64::from(self.raw())
    }

    fn from_u64(raw: u64) -> Option<Self> {
        u32::try_from(raw).ok().map(Self::new)
    }
}

impl sealed::Sealed for VcpuId {}

impl Id for VcpuId {
    const MAX: Self = Self::new(u32::MAX);

    fn to_u64(self) -> u64 {
        u64::from(self.raw())
    }

    fn from_u64(raw: u64) -> Option<Self> {
        u32::try_from(raw).ok().map(Self::new)
    }
}

impl sealed::Sealed for RegionId {}

impl Id for RegionId {
    const MAX: Self = Self::new(u32::MAX);

    fn to_u64(self) -> u64 {
        u64::from(self.raw())
    }

    fn from_u64(raw: u64) -> Option<Self> {
        u32::try_from(raw).ok().map(Self::new)
    }
}

impl sealed::Sealed for BackingId {}

impl Id for BackingId {
    const MAX: Self = Self::new(u32::MAX);

    fn to_u64(self) -> u64 {
        u64::from(self.raw())
    }

    fn from_u64(raw: u64) -> Option<Self> {
        u32::try_from(raw).ok().map(Self::new)
    }
}

/// Errors returned by [`IdLedger`] operations.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum IdLedgerError<I: Debug> {
    /// Requested ID is already reserved.
    #[error("id {0:?} is already reserved")]
    Occupied(I),
    /// Candidate range has no free IDs left.
    #[error("no free id in candidate range")]
    Exhausted,
    /// ID to release was not found in the ledger.
    #[error("id {0:?} is not reserved")]
    NotFound(I),
}

/// Immutable, replayable ledger of unique resource IDs mapped to owners.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    try_from = "RawIdLedger<I, K>",
    into = "RawIdLedger<I, K>",
    bound(
        serialize = "I: Id + Serialize, K: Clone + Eq + Serialize",
        deserialize = "I: Id + DeserializeOwned, K: Clone + Eq + DeserializeOwned"
    )
)]
pub struct IdLedger<I: Ord, K> {
    entries: BTreeMap<I, K>,
}

#[derive(Serialize, Deserialize)]
#[serde(bound(
    serialize = "I: Id + Serialize, K: Serialize",
    deserialize = "I: Id + DeserializeOwned, K: DeserializeOwned"
))]
struct RawIdLedger<I, K>(Vec<(I, K)>);

impl<I: Id, K: Clone + Eq> TryFrom<RawIdLedger<I, K>> for IdLedger<I, K> {
    type Error = IdLedgerError<I>;

    fn try_from(raw: RawIdLedger<I, K>) -> Result<Self, Self::Error> {
        Self::replay(raw.0)
    }
}

impl<I: Id, K: Clone + Eq> From<IdLedger<I, K>> for RawIdLedger<I, K> {
    fn from(ledger: IdLedger<I, K>) -> Self {
        Self(
            ledger
                .records()
                .map(|(id, owner)| (id, owner.clone()))
                .collect(),
        )
    }
}

impl<I: Id, K> Default for IdLedger<I, K> {
    fn default() -> Self {
        Self::new()
    }
}

impl<I: Id, K> IdLedger<I, K> {
    /// Creates an empty ID ledger.
    pub fn new() -> Self {
        Self {
            entries: BTreeMap::new(),
        }
    }

    /// Returns an iterator over all reserved `(id, owner)` pairs in ascending ID order.
    pub fn records(&self) -> impl Iterator<Item = (I, &K)> {
        self.entries.iter().map(|(&id, owner)| (id, owner))
    }
}

impl<I: Id, K: Clone + Eq> IdLedger<I, K> {
    /// Reserves an exact ID for `owner`, failing if it is already occupied.
    pub fn reserve_exact(&self, id: I, owner: K) -> Result<Self, IdLedgerError<I>> {
        if self.entries.contains_key(&id) {
            return Err(IdLedgerError::Occupied(id));
        }
        let mut entries = self.entries.clone();
        entries.insert(id, owner);
        Ok(Self { entries })
    }

    /// Allocates the smallest free ID within `candidates` for `owner`.
    pub fn allocate(
        &self,
        candidates: RangeInclusive<I>,
        owner: K,
    ) -> Result<(Self, I), IdLedgerError<I>> {
        let start_u64 = candidates.start().to_u64();
        let end_u64 = candidates.end().to_u64();
        if start_u64 > end_u64 {
            return Err(IdLedgerError::Exhausted);
        }

        let mut next = start_u64;
        for (&occupied, _) in self.entries.range(*candidates.start()..=*candidates.end()) {
            let occ_u64 = occupied.to_u64();
            if occ_u64 > next {
                break;
            }
            if occ_u64 == end_u64 {
                return Err(IdLedgerError::Exhausted);
            }
            next = occ_u64 + 1;
        }

        let chosen = I::from_u64(next).expect("candidate id lies within inclusive range");
        let mut entries = self.entries.clone();
        entries.insert(chosen, owner);
        Ok((Self { entries }, chosen))
    }

    /// Releases a previously-reserved ID, returning the updated ledger and owner.
    pub fn release(&self, id: I) -> Result<(Self, K), IdLedgerError<I>> {
        if !self.entries.contains_key(&id) {
            return Err(IdLedgerError::NotFound(id));
        }
        let mut entries = self.entries.clone();
        let owner = entries
            .remove(&id)
            .expect("entry was just verified present");
        Ok((Self { entries }, owner))
    }

    /// Rebuilds a ledger from recorded reservations via `reserve_exact` only.
    pub fn replay(records: impl IntoIterator<Item = (I, K)>) -> Result<Self, IdLedgerError<I>> {
        let mut ledger = Self::new();
        for (id, owner) in records {
            ledger = ledger.reserve_exact(id, owner)?;
        }
        Ok(ledger)
    }
}

#[cfg(test)]
mod tests {
    use proptest::strategy::{Just, Strategy};
    use proptest::{collection, prop_assert_eq, prop_oneof, proptest};

    use super::{IdLedger, IdLedgerError};
    use crate::id::MemslotId;

    #[derive(Debug, Clone)]
    enum Op {
        Reserve { id: u16, owner: u8 },
        Allocate { owner: u8 },
        Release { idx: usize },
    }

    fn op_strategy() -> impl Strategy<Value = Op> {
        prop_oneof![
            (0u16..=31, 0u8..=15).prop_map(|(id, owner)| Op::Reserve { id, owner }),
            (0u8..=15).prop_map(|owner| Op::Allocate { owner }),
            (0usize..32).prop_map(|idx| Op::Release { idx }),
        ]
    }

    #[test]
    fn exhausted_and_occupied_errors() {
        let empty = IdLedger::<MemslotId, u8>::new();
        let range = MemslotId::new(0)..=MemslotId::new(1);
        let (l1, id0) = empty.allocate(range.clone(), 10).unwrap();
        let (l2, id1) = l1.allocate(range.clone(), 20).unwrap();
        assert_eq!(id0, MemslotId::new(0));
        assert_eq!(id1, MemslotId::new(1));
        assert_eq!(l2.allocate(range, 30), Err(IdLedgerError::Exhausted));
        assert_eq!(
            l2.reserve_exact(MemslotId::new(0), 99),
            Err(IdLedgerError::Occupied(MemslotId::new(0)))
        );
        assert_eq!(
            l2.release(MemslotId::new(2)),
            Err(IdLedgerError::NotFound(MemslotId::new(2)))
        );
    }

    proptest! {
        #[test]
        fn id_ledger_invariants(ops in collection::vec(op_strategy(), 0..64)) {
            let candidates = MemslotId::new(0)..=MemslotId::new(31);
            let mut ledger = IdLedger::<MemslotId, u8>::new();

            for op in ops {
                match op {
                    Op::Reserve { id, owner } => {
                        let id = MemslotId::new(id);
                        let before = ledger.clone();
                        if let Ok(next) = ledger.reserve_exact(id, owner) {
                            let (restored, got_owner) = next.release(id).unwrap();
                            prop_assert_eq!(got_owner, owner);
                            prop_assert_eq!(restored, before);
                            ledger = next;
                        }
                    }
                    Op::Allocate { owner } => {
                        if let Ok((next, id)) = ledger.allocate(candidates.clone(), owner) {
                            let (restored, got_owner) = next.release(id).unwrap();
                            prop_assert_eq!(got_owner, owner);
                            prop_assert_eq!(restored, ledger);
                            ledger = next;
                        }
                    }
                    Op::Release { idx } => {
                        let current: Vec<_> = ledger.records().map(|(id, _)| id).collect();
                        if !current.is_empty() {
                            let target = current[idx % current.len()];
                            let (next, _) = ledger.release(target).unwrap();
                            ledger = next;
                        }
                    }
                }
            }

            let records: Vec<_> = ledger.records().map(|(id, owner)| (id, *owner)).collect();
            for pair in records.windows(2) {
                assert!(pair[0].0 < pair[1].0);
            }

            let replayed = IdLedger::replay(records).unwrap();
            prop_assert_eq!(&replayed, &ledger);

            let json = serde_json::to_string(&ledger).unwrap();
            let from_json: IdLedger<MemslotId, u8> = serde_json::from_str(&json).unwrap();
            prop_assert_eq!(&from_json, &ledger);
        }

        #[test]
        fn id_ledger_replay_is_order_independent(
            records_and_perm in collection::vec((0u16..=31, 0u8..=7), 0..32)
                .prop_flat_map(|specs| {
                    let mut ledger = IdLedger::<MemslotId, u8>::new();
                    for (id, owner) in specs {
                        if let Ok(next) = ledger.reserve_exact(MemslotId::new(id), owner) {
                            ledger = next;
                        }
                    }
                    let records: Vec<_> = ledger.records().map(|(id, owner)| (id, *owner)).collect();
                    (Just(ledger), Just(records.clone()).prop_shuffle())
                })
        ) {
            let (expected, shuffled) = records_and_perm;
            let replayed = IdLedger::replay(shuffled).unwrap();
            prop_assert_eq!(replayed, expected);
        }
    }
}

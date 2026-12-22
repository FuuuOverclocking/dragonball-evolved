//! Summary of how long something took, each time it happened.

use std::fmt::{self, Display, Formatter};
use std::time::Duration;

/// Number, sum and maximum of the durations added so far.
///
/// [`Self::merge`] is associative and commutative with the default as its identity, so the result
/// does not depend on who counted what, or on the order in which the counts arrive.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct DurationTally {
    count: u64,
    total: Duration,
    longest: Duration,
}

impl DurationTally {
    pub(crate) fn with(self, duration: Duration) -> Self {
        self.merge(Self {
            count: 1,
            total: duration,
            longest: duration,
        })
    }

    pub(crate) fn merge(self, other: Self) -> Self {
        Self {
            count: self.count.saturating_add(other.count),
            total: self.total.saturating_add(other.total),
            longest: self.longest.max(other.longest),
        }
    }
}

impl Display for DurationTally {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        let Self {
            count,
            total,
            longest,
        } = self;
        write!(f, "{count} in {total:.1?} (longest {longest:.1?})")
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use proptest::prelude::*;

    use super::DurationTally;

    fn tally(micros: &[u64]) -> DurationTally {
        micros
            .iter()
            .fold(DurationTally::default(), |tally, &micros| {
                tally.with(Duration::from_micros(micros))
            })
    }

    proptest! {
        #[test]
        fn merging_tallies_equals_counting_in_one_place(
            a in prop::collection::vec(any::<u64>(), 0..8),
            b in prop::collection::vec(any::<u64>(), 0..8),
        ) {
            let all = tally(&[a.as_slice(), &b].concat());
            prop_assert_eq!(tally(&a).merge(tally(&b)), all);
            prop_assert_eq!(tally(&b).merge(tally(&a)), all);
        }
    }
}

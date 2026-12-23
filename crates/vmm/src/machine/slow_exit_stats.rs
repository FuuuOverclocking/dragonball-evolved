//! What slow exits cost: how many there were, and how long they took.
//!
//! A slow exit costs its vCPU far more time than `vmm-main` spends on it, because two threads have
//! to wake each other up. Both are therefore measured, each by the thread that can see it.

use std::collections::BTreeMap;
use std::fmt::{self, Display, Formatter};
use std::time::Duration;

use crate::duration_tally::DurationTally;

/// What a slow exit accessed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum SlowExitClass {
    Com1,
    I8042,
    /// The ACPI sleep registers.
    Sleep,
    /// PCI configuration space.
    Ecam,
    PciBar,
    UnclaimedPio,
    UnclaimedMmio,
}

/// Slow exits of one machine.
#[derive(Debug, Default)]
pub(crate) struct SlowExitStats {
    /// Time `vmm-main` spent on accesses, excluding the answer.
    handled: BTreeMap<SlowExitClass, DurationTally>,
    /// Time vCPUs spent waiting for answers. Lacks the vCPUs that have not exited.
    waited: DurationTally,
}

impl SlowExitStats {
    pub(crate) fn handled(&mut self, class: SlowExitClass, took: Duration) {
        let tally = self.handled.entry(class).or_default();
        *tally = tally.with(took);
    }

    pub(crate) fn waited(&mut self, by_vcpu: DurationTally) {
        self.waited = self.waited.merge(by_vcpu);
    }
}

impl Display for SlowExitStats {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(f, "vCPUs waited for {}; vmm-main handled", self.waited)?;
        if self.handled.is_empty() {
            return write!(f, " none");
        }
        for (i, (class, tally)) in self.handled.iter().enumerate() {
            let separator = if i == 0 { "" } else { "," };
            write!(f, "{separator} {class:?} {tally}")?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{SlowExitClass, SlowExitStats};
    use crate::duration_tally::DurationTally;

    #[test]
    fn stats_read_as_one_line() {
        let mut stats = SlowExitStats::default();
        assert_eq!(
            stats.to_string(),
            "vCPUs waited for 0 in 0.0ns (longest 0.0ns); vmm-main handled none"
        );

        stats.handled(SlowExitClass::UnclaimedPio, Duration::from_micros(1));
        stats.handled(SlowExitClass::Com1, Duration::from_micros(2));
        stats.handled(SlowExitClass::Com1, Duration::from_micros(4));
        let waits = DurationTally::default().with(Duration::from_micros(10));
        stats.waited(waits.with(Duration::from_micros(20)));
        stats.waited(DurationTally::default().with(Duration::from_micros(30)));
        assert_eq!(
            stats.to_string(),
            "vCPUs waited for 3 in 60.0µs (longest 30.0µs); vmm-main handled \
             Com1 2 in 6.0µs (longest 4.0µs), UnclaimedPio 1 in 1.0µs (longest 1.0µs)"
        );
    }
}

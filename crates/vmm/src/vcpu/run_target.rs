//! Level-triggered per-vCPU control slot with an absorbing [`RunTarget::Exit`] state.
//!
//! `vmm-main` publishes what it wants and the vCPU thread acts on whatever is current when it looks,
//! so a target that is replaced before the vCPU sees it needs no undoing.

use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};

use crate::kvm::PausedCycles;

/// Identifies one round of parking the vCPUs.
///
/// A vCPU may report that it parked just as the round is called off. Without the epoch, the next
/// round would count that report as its own while the vCPU runs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct ParkEpoch(u64);

impl ParkEpoch {
    /// Returns the epoch of the next round.
    pub(crate) fn next(self) -> Self {
        Self(self.0 + 1)
    }
}

/// Desired execution state published by `vmm-main` for one vCPU thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RunTarget {
    /// Continue running `KVM_RUN`, with a TSC that leaves out these cycles.
    Run(PausedCycles),
    /// Finish the current instruction, report `Parked` with this epoch, and stay out of the guest
    /// until the target changes.
    Park(ParkEpoch),
    /// Absorbing terminal target: leave the vCPU loop without re-entering guest mode.
    Exit,
}

impl RunTarget {
    pub(crate) fn is_run(self) -> bool {
        matches!(self, Self::Run(_))
    }
}

impl Default for RunTarget {
    fn default() -> Self {
        Self::Run(PausedCycles::default())
    }
}

struct Slot {
    target: Mutex<RunTarget>,
    changed: Condvar,
}

impl Slot {
    fn lock(&self) -> MutexGuard<'_, RunTarget> {
        self.target.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Blocks while `unwanted` holds for the target, and returns the one that ends the wait.
    fn wait_while(&self, unwanted: impl Fn(RunTarget) -> bool) -> RunTarget {
        *self
            .changed
            .wait_while(self.lock(), |target| unwanted(*target))
            .unwrap_or_else(PoisonError::into_inner)
    }
}

/// Exclusive write capability held by `vmm-main` for one vCPU's [`RunTarget`] slot.
pub(crate) struct RunTargetWriter {
    slot: Arc<Slot>,
}

/// Exclusive read/wait capability moved into the owning vCPU thread.
pub(crate) struct RunTargetReader {
    slot: Arc<Slot>,
}

/// Creates a paired `(writer, reader)` [`RunTarget`] slot initialized to a [`RunTarget::Run`]
/// that nothing has paused yet.
pub(crate) fn run_target_slot() -> (RunTargetWriter, RunTargetReader) {
    let slot = Arc::new(Slot {
        target: Mutex::new(RunTarget::default()),
        changed: Condvar::new(),
    });
    (
        RunTargetWriter {
            slot: Arc::clone(&slot),
        },
        RunTargetReader { slot },
    )
}

impl RunTargetWriter {
    /// Publishes `target` and wakes the vCPU thread if it waits for a change. [`RunTarget::Exit`]
    /// is final: later targets are ignored.
    pub(crate) fn set(&self, target: RunTarget) {
        let mut current = self.slot.lock();
        if *current != RunTarget::Exit {
            *current = target;
        }
        drop(current);
        self.slot.changed.notify_all();
    }

    /// Reads the current target value.
    pub(crate) fn get(&self) -> RunTarget {
        *self.slot.lock()
    }
}

impl RunTargetReader {
    /// Reads the current target value without blocking.
    pub(crate) fn get(&self) -> RunTarget {
        *self.slot.lock()
    }

    /// Blocks while the target is `seen`, and returns the one that replaced it.
    pub(crate) fn wait_for_change(&self, seen: RunTarget) -> RunTarget {
        self.slot.wait_while(|target| target == seen)
    }

    /// Blocks until the slot reaches [`RunTarget::Exit`].
    pub(crate) fn wait_for_exit(&self) {
        self.slot.wait_while(|target| target != RunTarget::Exit);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;

    use super::{ParkEpoch, RunTarget, run_target_slot};

    #[test]
    fn the_latest_target_wins_until_exit_which_is_final() {
        let (writer, reader) = run_target_slot();
        let park = RunTarget::Park(ParkEpoch::default());
        assert_eq!(reader.get(), RunTarget::default());

        for target in [park, RunTarget::default(), park, RunTarget::Exit] {
            writer.set(target);
            assert_eq!(writer.get(), target);
            assert_eq!(reader.get(), target);
        }
        for late in [RunTarget::default(), park, RunTarget::Exit] {
            writer.set(late);
            assert_eq!(reader.get(), RunTarget::Exit);
        }
    }

    #[test]
    fn waiting_ends_only_at_the_awaited_target() {
        let (writer, reader) = run_target_slot();
        let first = ParkEpoch::default();
        let second = RunTarget::Park(first.next());
        let first = RunTarget::Park(first);
        writer.set(first);
        let (woke_tx, woke) = mpsc::channel();

        thread::scope(|scope| {
            scope.spawn(move || {
                woke_tx.send(reader.wait_for_change(first)).unwrap();
                reader.wait_for_exit();
                woke_tx.send(reader.get()).unwrap();
            });

            writer.set(first);
            assert!(woke.recv_timeout(Duration::from_millis(50)).is_err());
            writer.set(second);
            assert_eq!(woke.recv_timeout(Duration::from_secs(5)), Ok(second));
            writer.set(RunTarget::default());
            assert!(woke.recv_timeout(Duration::from_millis(50)).is_err());
            writer.set(RunTarget::Exit);
            assert_eq!(
                woke.recv_timeout(Duration::from_secs(5)),
                Ok(RunTarget::Exit)
            );
        });
    }
}

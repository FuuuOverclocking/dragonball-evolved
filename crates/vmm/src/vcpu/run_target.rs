//! Level-triggered per-vCPU control slot with an absorbing [`RunTarget::Exit`] state.
//!
//! `vmm-main` publishes what it wants and the vCPU thread acts on whatever is current when it looks,
//! so a target that is replaced before the vCPU sees it needs no undoing.
//!
//! Besides that, a parked vCPU can be asked for its state, once per request.

use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};

use crate::kvm::{FrozenTsc, PausedCycles};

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

/// Why a parked vCPU stops waiting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Wake {
    /// There is another target.
    Target(RunTarget),
    /// `vmm-main` wants the state of the vCPU, whose clock stopped at this time.
    Capture(FrozenTsc),
}

#[derive(Default)]
struct Content {
    target: RunTarget,
    capture: Option<FrozenTsc>,
}

struct Slot {
    content: Mutex<Content>,
    changed: Condvar,
}

impl Slot {
    fn lock(&self) -> MutexGuard<'_, Content> {
        self.content.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Blocks while `unwanted` holds, and returns what ends the wait.
    fn wait_while(&self, unwanted: impl Fn(&Content) -> bool) -> MutexGuard<'_, Content> {
        self.changed
            .wait_while(self.lock(), |content| unwanted(content))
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

/// Creates a paired `(writer, reader)` [`RunTarget`] slot that starts with `target`.
pub(crate) fn run_target_slot(target: RunTarget) -> (RunTargetWriter, RunTargetReader) {
    let content = Content {
        target,
        capture: None,
    };
    let slot = Arc::new(Slot {
        content: Mutex::new(content),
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
        let mut content = self.slot.lock();
        if content.target != RunTarget::Exit {
            content.target = target;
        }
        drop(content);
        self.slot.changed.notify_all();
    }

    /// Asks a vCPU that has parked for its state, given when the clocks stopped.
    pub(crate) fn capture(&self, frozen: FrozenTsc) {
        self.slot.lock().capture = Some(frozen);
        self.slot.changed.notify_all();
    }

    /// Reads the current target value.
    pub(crate) fn get(&self) -> RunTarget {
        self.slot.lock().target
    }
}

impl RunTargetReader {
    /// Reads the current target value without blocking.
    pub(crate) fn get(&self) -> RunTarget {
        self.slot.lock().target
    }

    /// Blocks while the target is `seen` and nobody asks for the state of the vCPU. Another target
    /// comes first.
    pub(crate) fn wait_parked(&self, seen: RunTarget) -> Wake {
        let mut content = self
            .slot
            .wait_while(|content| content.target == seen && content.capture.is_none());
        let capture = content.capture.take();
        match capture {
            Some(frozen) if content.target == seen => Wake::Capture(frozen),
            _ => Wake::Target(content.target),
        }
    }

    /// Blocks until the slot reaches [`RunTarget::Exit`].
    pub(crate) fn wait_for_exit(&self) {
        let _content = self
            .slot
            .wait_while(|content| content.target != RunTarget::Exit);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;

    use super::{ParkEpoch, RunTarget, Wake, run_target_slot};
    use crate::kvm::FrozenTsc;

    #[test]
    fn the_latest_target_wins_until_exit_which_is_final() {
        let (writer, reader) = run_target_slot(RunTarget::default());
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
        let (writer, reader) = run_target_slot(RunTarget::default());
        let first = ParkEpoch::default();
        let second = RunTarget::Park(first.next());
        let first = RunTarget::Park(first);
        writer.set(first);
        let (woke_tx, woke) = mpsc::channel();

        thread::scope(|scope| {
            scope.spawn(move || {
                woke_tx.send(reader.wait_parked(first)).unwrap();
                reader.wait_for_exit();
                woke_tx.send(Wake::Target(reader.get())).unwrap();
            });

            writer.set(first);
            assert!(woke.recv_timeout(Duration::from_millis(50)).is_err());
            writer.set(second);
            let woken = woke.recv_timeout(Duration::from_secs(5));
            assert_eq!(woken, Ok(Wake::Target(second)));
            writer.set(RunTarget::default());
            assert!(woke.recv_timeout(Duration::from_millis(50)).is_err());
            writer.set(RunTarget::Exit);
            let woken = woke.recv_timeout(Duration::from_secs(5));
            assert_eq!(woken, Ok(Wake::Target(RunTarget::Exit)));
        });
    }

    #[test]
    fn a_parked_vcpu_is_asked_for_its_state_once_per_request() {
        let park = RunTarget::Park(ParkEpoch::default());
        let (writer, reader) = run_target_slot(park);
        let frozen = FrozenTsc::default();
        for _ in 0..2 {
            writer.capture(frozen);
            assert_eq!(reader.wait_parked(park), Wake::Capture(frozen));
        }
        // Whoever has to go does not answer anymore.
        writer.capture(frozen);
        writer.set(RunTarget::Exit);
        assert_eq!(reader.wait_parked(park), Wake::Target(RunTarget::Exit));
    }
}

//! Level-triggered per-vCPU control slot with an absorbing [`RunTarget::Exit`] state.

use std::sync::{Arc, Condvar, Mutex, PoisonError};

/// Desired execution state published by `vmm-main` for one vCPU thread.
///
/// `Park` will be added alongside `Pause` support. With only `Run` and `Exit`, `Exit` is
/// absorbing by construction because [`RunTargetWriter`] exposes no transition back to `Run`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RunTarget {
    /// Continue running `KVM_RUN`.
    Run,
    /// Absorbing terminal target: leave the vCPU loop without re-entering guest mode.
    Exit,
}

struct Slot {
    target: Mutex<RunTarget>,
    changed: Condvar,
}

/// Exclusive write capability held by `vmm-main` for one vCPU's [`RunTarget`] slot.
pub(crate) struct RunTargetWriter {
    slot: Arc<Slot>,
}

/// Exclusive read/wait capability moved into the owning vCPU thread.
pub(crate) struct RunTargetReader {
    slot: Arc<Slot>,
}

/// Creates a paired `(writer, reader)` [`RunTarget`] slot initialized to [`RunTarget::Run`].
pub(crate) fn run_target_slot() -> (RunTargetWriter, RunTargetReader) {
    let slot = Arc::new(Slot {
        target: Mutex::new(RunTarget::Run),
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
    /// Transitions the slot to the absorbing [`RunTarget::Exit`] state and wakes any waiter.
    pub(crate) fn set_exit(&self) {
        let mut guard = self
            .slot
            .target
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        *guard = RunTarget::Exit;
        drop(guard);
        self.slot.changed.notify_all();
    }

    /// Reads the current target value.
    pub(crate) fn get(&self) -> RunTarget {
        *self
            .slot
            .target
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

impl RunTargetReader {
    /// Reads the current target value without blocking.
    pub(crate) fn get(&self) -> RunTarget {
        *self
            .slot
            .target
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Blocks until the slot reaches [`RunTarget::Exit`].
    pub(crate) fn wait_for_exit(&self) {
        let mut guard = self
            .slot
            .target
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        while *guard != RunTarget::Exit {
            guard = self
                .slot
                .changed
                .wait(guard)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;

    use super::{RunTarget, run_target_slot};

    #[test]
    fn initial_target_is_run_and_set_exit_is_idempotent() {
        let (writer, reader) = run_target_slot();
        assert_eq!(writer.get(), RunTarget::Run);
        assert_eq!(reader.get(), RunTarget::Run);

        writer.set_exit();
        assert_eq!(writer.get(), RunTarget::Exit);
        assert_eq!(reader.get(), RunTarget::Exit);

        writer.set_exit();
        assert_eq!(writer.get(), RunTarget::Exit);
        assert_eq!(reader.get(), RunTarget::Exit);
    }

    #[test]
    fn wait_for_exit_wakes_on_set_exit() {
        let (writer, reader) = run_target_slot();
        let (started_tx, started_rx) = mpsc::channel();
        let (woke_tx, woke_rx) = mpsc::channel();

        thread::scope(|scope| {
            let handle = scope.spawn(move || {
                started_tx.send(()).unwrap();
                reader.wait_for_exit();
                woke_tx.send(()).unwrap();
            });

            started_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            writer.set_exit();
            woke_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("wait_for_exit did not wake after set_exit");
            handle.join().unwrap();
        });
    }
}

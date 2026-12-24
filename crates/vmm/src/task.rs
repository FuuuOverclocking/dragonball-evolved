//! Work that `vmm-main` cannot wait for, because it takes as long as the disks of the host do.
//!
//! Each task has a thread of its own. There is at most one at a time, and none in most VMMs, so a
//! pool would only add a queue to reason about.

use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use threads::Thread;

/// The work was called off, and nobody is interested in it anymore.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("called off")]
pub(crate) struct Cancelled;

/// Tells the thread of a task whether to go on.
#[derive(Debug, Clone, Default)]
pub(crate) struct CancelFlag(Arc<AtomicBool>);

impl CancelFlag {
    /// Fails once the task was dropped. To be called between any two steps that take long.
    pub(crate) fn check(&self) -> Result<(), Cancelled> {
        if self.0.load(Ordering::Relaxed) {
            Err(Cancelled)
        } else {
            Ok(())
        }
    }

    fn set(&self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// Work in progress. Dropping it calls the work off, without waiting for its thread.
pub(crate) struct Task<T> {
    result: oneshot::AsyncReceiver<T>,
    cancel: CancelFlag,
}

impl<T> Task<T> {
    /// Returns a task that has ended with `result` before it began.
    pub(crate) fn ready(result: T) -> Self {
        let (sender, receiver) = oneshot::channel();
        let _ = sender.send(result);
        Self {
            result: receiver.into_future(),
            cancel: CancelFlag::default(),
        }
    }

    /// Starts `work` on a new `thread`.
    pub(crate) fn spawn(
        thread: &'static Thread,
        work: impl FnOnce(&CancelFlag) -> T + Send + 'static,
    ) -> io::Result<Self>
    where
        T: Send + 'static,
    {
        let (sender, receiver) = oneshot::channel();
        let cancel = CancelFlag::default();
        let flag = cancel.clone();
        thread.spawn(move || {
            // Nobody listens if the task was called off just now.
            let _ = sender.send(work(&flag));
        })?;
        Ok(Self {
            result: receiver.into_future(),
            cancel,
        })
    }

    /// Waits for the result, or returns `None` if the work panicked. Not to be called again after
    /// that.
    ///
    /// Cancel-safe: the result stays with the task until this returns it.
    pub(crate) async fn finished(&mut self) -> Option<T> {
        (&mut self.result).await.ok()
    }
}

impl<T> Drop for Task<T> {
    fn drop(&mut self) {
        self.cancel.set();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;

    use threads::SNAPSHOT;

    use super::*;

    #[tokio::test]
    async fn a_task_yields_its_result_unless_it_panics() {
        let mut task = Task::spawn(&SNAPSHOT, |_| 7).unwrap();
        assert_eq!(task.finished().await, Some(7));
        assert_eq!(Task::ready(7).finished().await, Some(7));
        let mut task = Task::<()>::spawn(&SNAPSHOT, |_| panic!("on purpose")).unwrap();
        assert_eq!(task.finished().await, None);
    }

    #[test]
    fn dropping_a_task_calls_it_off() {
        let (sender, stopped) = mpsc::channel();
        let task = Task::spawn(&SNAPSHOT, move |cancel| {
            while cancel.check().is_ok() {
                thread::yield_now();
            }
            sender.send(()).unwrap();
        })
        .unwrap();
        assert!(stopped.recv_timeout(Duration::from_millis(50)).is_err());
        drop(task);
        stopped.recv_timeout(Duration::from_secs(5)).unwrap();
    }
}

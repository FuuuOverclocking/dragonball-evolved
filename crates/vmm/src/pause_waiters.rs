//! The `PauseVm` requests that wait for the machine to pause.
//!
//! They only observe the lifecycle: what to answer follows from the state the VMM is in, and no
//! answer changes that state. So the shell holds them, and [`Vmm`] stays plain data.
//!
//! # Invariants
//!
//! - **Every waiter is answered exactly once:** [`PauseWaiters::settle`] leaves nobody waiting
//!   unless the VMM is still pausing, and then only those whose time is not up.
//! - **No answer about another pause:** this needs the shell to settle after every transition,
//!   before a new pause can begin.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use api::{ApiError, ApiErrorKind, ApiResult, ReplyToken};
use logger::warn_unlimited;

use crate::lifecycle::Vmm;

/// How long a `PauseVm` waits for the machine to pause.
pub(crate) const PAUSE_TIMEOUT: Duration = Duration::from_secs(60);

struct Waiter {
    reply: ReplyToken<ApiResult<()>>,
    deadline: Instant,
}

/// The waiters in the order they asked, so the first one times out first.
#[derive(Default)]
pub(crate) struct PauseWaiters(VecDeque<Waiter>);

impl PauseWaiters {
    /// Adds a request received at `now`.
    pub(crate) fn add(&mut self, now: Instant, reply: ReplyToken<ApiResult<()>>) {
        self.0.push_back(Waiter {
            reply,
            deadline: now + PAUSE_TIMEOUT,
        });
    }

    /// Returns when the next waiter times out.
    pub(crate) fn deadline(&self) -> Option<Instant> {
        self.0.front().map(|waiter| waiter.deadline)
    }

    /// Answers everyone who need not wait any longer, now that the VMM is in the state `vmm`.
    pub(crate) fn settle(&mut self, now: Instant, vmm: &Vmm) {
        match vmm {
            Vmm::Pausing(state) => {
                let expired = self.0.partition_point(|waiter| waiter.deadline <= now);
                if expired > 0 {
                    warn_unlimited!(
                        "The VM is still pausing after {PAUSE_TIMEOUT:?}, waiting for {:?}",
                        state.pending()
                    );
                }
                self.answer(expired, || {
                    Err(ApiError::new(
                        ApiErrorKind::TimedOut,
                        format_args!("the VM is still pausing, waiting for {:?}", state.pending()),
                    ))
                });
            }
            Vmm::Paused(_) | Vmm::Saving(_) => self.answer(self.0.len(), || Ok(())),
            Vmm::Running(_) => self.answer(self.0.len(), || {
                Err(ApiError::new(
                    ApiErrorKind::Aborted,
                    "the VM was resumed before it had paused",
                ))
            }),
            Vmm::Stopping(_) => self.preempt(),
            Vmm::Configuring(_) | Vmm::Importing(_) => {
                debug_assert!(self.0.is_empty(), "there is nothing to pause");
            }
        }
    }

    /// Tells everyone that the VM stopped instead.
    pub(crate) fn preempt(&mut self) {
        self.answer(self.0.len(), || {
            Err(ApiError::new(
                ApiErrorKind::ShuttingDown,
                "the VM stopped before it had paused",
            ))
        });
    }

    /// Answers the first `count` waiters.
    fn answer(&mut self, count: usize, result: impl Fn() -> ApiResult<()>) {
        for waiter in self.0.drain(..count) {
            waiter.reply.send(result());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lifecycle::testing;

    type Receiver = oneshot::Receiver<ApiResult<()>>;

    /// Three waiters that asked one second apart, starting at `t0`.
    fn three_waiters(t0: Instant) -> (PauseWaiters, [Receiver; 3]) {
        let mut waiters = PauseWaiters::default();
        let receivers = [0, 1, 2].map(|secs| {
            let (sender, receiver) = oneshot::channel();
            waiters.add(t0 + Duration::from_secs(secs), sender.into());
            receiver
        });
        (waiters, receivers)
    }

    fn kinds(receivers: &[Receiver]) -> Vec<Option<Result<(), ApiErrorKind>>> {
        let kind = |receiver: &Receiver| {
            let answer = receiver.try_recv().ok()?;
            Some(answer.map_err(|error| error.kind()))
        };
        receivers.iter().map(kind).collect()
    }

    #[test]
    fn a_pause_that_has_ended_is_reported_to_everyone() {
        let t0 = Instant::now();
        // A result is worth more than a timeout, even if both are due.
        for now in [t0, t0 + 2 * PAUSE_TIMEOUT] {
            for (vmm, expected) in [
                (testing::paused(2), Ok(())),
                (testing::running(2), Err(ApiErrorKind::Aborted)),
                (testing::stopping(2, t0), Err(ApiErrorKind::ShuttingDown)),
            ] {
                let (mut waiters, receivers) = three_waiters(t0);
                waiters.settle(now, &vmm);
                assert_eq!(kinds(&receivers), [Some(expected); 3]);
                assert_eq!(waiters.deadline(), None);
            }
        }

        let (mut waiters, receivers) = three_waiters(t0);
        waiters.preempt();
        let interrupted = Some(Err(ApiErrorKind::ShuttingDown));
        assert_eq!(kinds(&receivers), [interrupted; 3]);
    }

    #[test]
    fn a_pause_in_progress_is_reported_to_each_waiter_once_its_time_is_up() {
        let t0 = Instant::now();
        let t2 = t0 + Duration::from_secs(2);
        let vmm = testing::pausing(2);
        let (mut waiters, receivers) = three_waiters(t0);
        assert_eq!(waiters.deadline(), Some(t0 + PAUSE_TIMEOUT));

        waiters.settle(t0 + PAUSE_TIMEOUT - Duration::from_nanos(1), &vmm);
        assert_eq!(kinds(&receivers), [None; 3]);

        // The second one is due exactly now, the first one is overdue.
        waiters.settle(t0 + PAUSE_TIMEOUT + Duration::from_secs(1), &vmm);
        let error = receivers[0].try_recv().unwrap().unwrap_err();
        assert_eq!(error.kind(), ApiErrorKind::TimedOut);
        assert!(error.to_string().contains("Vcpu"), "{error}");
        let timed_out = Some(Err(ApiErrorKind::TimedOut));
        assert_eq!(kinds(&receivers[1..]), [timed_out, None]);
        assert_eq!(waiters.deadline(), Some(t2 + PAUSE_TIMEOUT));

        // Whoever is left still learns how the pause ends.
        waiters.settle(t2, &testing::paused(2));
        assert_eq!(kinds(&receivers[2..]), [Some(Ok(()))]);
    }
}

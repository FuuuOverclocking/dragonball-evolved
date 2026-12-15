//! Pure `Running -> Stopping -> Finished` convergence decision layer.
//!
//! # Invariants
//!
//! - **Single stop broadcast:** [`Action::ExitAll`] is emitted at most once along any trace (only
//!   on the `Running -> Stopping` transition when at least one executor remains pending).
//! - **Absorbing shutdown:** Once in [`Phase::Stopping`], the state machine never transitions back
//!   to [`Phase::Running`].
//! - **Proof soundness:** [`AllExited`] has a private constructor and is minted only when
//!   `pending` becomes empty, guaranteeing that every tracked executor has exited before the shell
//!   may release `HostMemory`.
//! - **Order independence:** Once stopping begins, concurrent [`Event::Stop`] and [`Event::Exited`]
//!   arrivals converge to the same [`ExitFacts`] regardless of interleaving.

use std::collections::BTreeSet;

use crate::lifecycle::facts::{Executor, ExitFacts, FaultFact, StopCause};

/// Pure state while the VM is running with its tracked set of live executors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Running {
    executors: BTreeSet<Executor>,
}

impl Running {
    /// Creates a [`Running`] state tracking the given set of live executors.
    pub(crate) fn new(executors: BTreeSet<Executor>) -> Self {
        Self { executors }
    }
}

/// Pure state while draining executors toward VMM teardown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Stopping {
    facts: ExitFacts,
    pending: BTreeSet<Executor>,
}

impl Stopping {
    /// Returns the exit facts accumulated so far.
    pub(crate) fn facts(&self) -> &ExitFacts {
        &self.facts
    }

    /// Returns the executors that have not yet reported exit.
    pub(crate) fn pending(&self) -> &BTreeSet<Executor> {
        &self.pending
    }
}

/// Coarse lifecycle phase driven by [`step`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Phase {
    Running(Running),
    Stopping(Stopping),
}

/// Input event fed by the shell into [`step`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Event {
    Stop(StopCause),
    Exited { executor: Executor, panicked: bool },
    StoppingTimeout,
}

/// Side-effect command returned by [`step`] for the shell to execute in order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Action {
    /// Set every executor's `RunTarget` to `Exit` and kick all live executors.
    ExitAll,
    /// Arm the bounded stopping timeout deadline.
    ArmStoppingTimer,
}

/// Unforgeable proof token minted only when all tracked executors have exited.
///
/// The shell must present this token to unmap and release `HostMemory`.
#[derive(Debug)]
pub(crate) struct AllExited(());

/// Terminal outcome returned once stopping converges or times out.
#[derive(Debug)]
pub(crate) enum Finished {
    AllExited(ExitFacts, AllExited),
    TimedOut(ExitFacts),
}

/// Output of one pure lifecycle decision step.
#[derive(Debug)]
pub(crate) enum Step {
    Continue(Phase, Vec<Action>),
    Finished(Finished),
}

/// Advances the pure stopping-convergence state machine by one [`Event`].
pub(crate) fn step(phase: Phase, event: Event) -> Step {
    match (phase, event) {
        (Phase::Running(running), Event::Stop(cause)) => {
            let facts = ExitFacts::from(cause);
            let pending = running.executors;
            if pending.is_empty() {
                Step::Finished(Finished::AllExited(facts, AllExited(())))
            } else {
                Step::Continue(
                    Phase::Stopping(Stopping { facts, pending }),
                    vec![Action::ExitAll, Action::ArmStoppingTimer],
                )
            }
        }
        (Phase::Running(running), Event::Exited { executor, panicked }) => {
            let fault = if panicked {
                FaultFact::ExecutorPanicked(executor)
            } else {
                FaultFact::ExecutorExitedEarly(executor)
            };
            let facts = ExitFacts::from(StopCause::Fault(fault));
            let mut pending = running.executors;
            pending.remove(&executor);
            if pending.is_empty() {
                Step::Finished(Finished::AllExited(facts, AllExited(())))
            } else {
                Step::Continue(
                    Phase::Stopping(Stopping { facts, pending }),
                    vec![Action::ExitAll, Action::ArmStoppingTimer],
                )
            }
        }
        (Phase::Running(running), Event::StoppingTimeout) => {
            Step::Continue(Phase::Running(running), Vec::new())
        }
        (Phase::Stopping(mut stopping), Event::Stop(cause)) => {
            stopping.facts = stopping.facts.with(cause);
            Step::Continue(Phase::Stopping(stopping), Vec::new())
        }
        (Phase::Stopping(mut stopping), Event::Exited { executor, panicked }) => {
            stopping.pending.remove(&executor);
            if panicked {
                stopping.facts = stopping
                    .facts
                    .with(StopCause::Fault(FaultFact::ExecutorPanicked(executor)));
            }
            if stopping.pending.is_empty() {
                Step::Finished(Finished::AllExited(stopping.facts, AllExited(())))
            } else {
                Step::Continue(Phase::Stopping(stopping), Vec::new())
            }
        }
        (Phase::Stopping(stopping), Event::StoppingTimeout) => {
            let facts = stopping
                .facts
                .with(StopCause::Fault(FaultFact::StoppingTimeout {
                    lagging: stopping.pending,
                }));
            Step::Finished(Finished::TimedOut(facts))
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use primitive::VcpuId;
    use proptest::prelude::*;

    use super::{Action, Event, Finished, Phase, Running, Step, step};
    use crate::lifecycle::facts::{
        Executor, ExitFacts, FaultFact, GuestExitEvent, HostSignal, HostStopTrigger, StopCause,
    };

    fn executors(n: u32) -> BTreeSet<Executor> {
        (0..n).map(|i| Executor::Vcpu(VcpuId::new(i))).collect()
    }

    fn cause_strategy() -> impl Strategy<Value = StopCause> {
        prop_oneof![
            Just(StopCause::Host(HostStopTrigger::ShutdownVmm)),
            Just(StopCause::Host(HostStopTrigger::PowerOffVm)),
            Just(StopCause::Host(HostStopTrigger::Signal(HostSignal::Term))),
            Just(StopCause::Guest(GuestExitEvent::Poweroff)),
            Just(StopCause::Guest(GuestExitEvent::Reset)),
            Just(StopCause::Guest(GuestExitEvent::TripleFault)),
            (0u32..4).prop_map(|i| StopCause::Fault(FaultFact::VcpuInternalError {
                vcpu: VcpuId::new(i),
            })),
        ]
    }

    fn shuffled_events(n: u32) -> impl Strategy<Value = Vec<Event>> {
        (
            prop::collection::vec(cause_strategy(), 0..5),
            prop::collection::vec(any::<bool>(), n as usize),
        )
            .prop_flat_map(move |(stops, flags)| {
                let mut all: Vec<Event> = stops.into_iter().map(Event::Stop).collect();
                all.extend((0..n).zip(flags).map(|(i, panicked)| Event::Exited {
                    executor: Executor::Vcpu(VcpuId::new(i)),
                    panicked,
                }));
                Just(all).prop_shuffle()
            })
    }

    fn drive(
        n: u32,
        events: impl IntoIterator<Item = Event>,
    ) -> (Option<Finished>, usize, u32, ExitFacts) {
        let mut phase = Phase::Running(Running::new(executors(n)));
        let (mut expected, mut exit_all, mut exits) = (ExitFacts::default(), 0usize, 0u32);
        for event in events {
            match &event {
                Event::Stop(c) => expected = expected.with(c.clone()),
                Event::Exited { executor, panicked } => {
                    exits += 1;
                    if *panicked {
                        expected =
                            expected.with(StopCause::Fault(FaultFact::ExecutorPanicked(*executor)));
                    }
                }
                Event::StoppingTimeout => {}
            }
            match step(phase, event) {
                Step::Continue(next, actions) => {
                    exit_all += actions.iter().filter(|&&a| a == Action::ExitAll).count();
                    phase = next;
                }
                Step::Finished(done) => return (Some(done), exit_all, exits, expected),
            }
        }
        (None, exit_all, exits, expected)
    }

    proptest! {
        #[test]
        fn p1_stop_then_shuffled_events_converges_to_cause_union(
            (n, first, tail) in (1u32..=4)
                .prop_flat_map(|n| (Just(n), cause_strategy(), shuffled_events(n)))
        ) {
            let (done, _, exits, expected) =
                drive(n, std::iter::once(Event::Stop(first)).chain(tail));
            prop_assert_eq!(exits, n);
            let Some(Finished::AllExited(facts, _)) = done else {
                return Err(TestCaseError::fail("expected Finished::AllExited"));
            };
            prop_assert_eq!(facts, expected);
        }

        #[test]
        fn p2_any_shuffle_emits_exit_all_at_most_once_and_finishes_on_last_exit(
            (n, events) in (1u32..=4).prop_flat_map(|n| (Just(n), shuffled_events(n)))
        ) {
            let (done, exit_all, exits, _) = drive(n, events);
            prop_assert!(exit_all <= 1);
            prop_assert_eq!(exits, n);
            prop_assert!(matches!(done, Some(Finished::AllExited(_, _))));
        }

        #[test]
        fn p3_timeout_reports_exact_lagging_executors(
            (n, cause, exited) in (1u32..=4).prop_flat_map(|n| {
                let all: Vec<_> = (0..n).map(|i| Executor::Vcpu(VcpuId::new(i))).collect();
                (Just(n), cause_strategy(), Just(all).prop_shuffle(), 0..n as usize)
                    .prop_map(|(n, cause, mut s, k)| { s.truncate(k); (n, cause, s) })
            })
        ) {
            let mut lagging = executors(n);
            for e in &exited {
                lagging.remove(e);
            }
            let exits = exited
                .into_iter()
                .map(|executor| Event::Exited { executor, panicked: false });
            let trace = std::iter::once(Event::Stop(cause))
                .chain(exits)
                .chain(std::iter::once(Event::StoppingTimeout));
            let Some(Finished::TimedOut(facts)) = drive(n, trace).0 else {
                return Err(TestCaseError::fail("expected Finished::TimedOut"));
            };
            let expected = FaultFact::StoppingTimeout { lagging };
            prop_assert!(facts.faults.contains(&expected));
        }
    }

    #[test]
    fn empty_executors_finish_immediately_without_exit_all() {
        let cause = StopCause::Host(HostStopTrigger::ShutdownVmm);
        let Step::Finished(Finished::AllExited(facts, _)) = step(
            Phase::Running(Running::new(BTreeSet::new())),
            Event::Stop(cause.clone()),
        ) else {
            panic!("expected immediate AllExited");
        };
        assert_eq!(facts, ExitFacts::from(cause));
    }

    #[test]
    fn duplicate_exited_is_idempotent_and_timeout_in_running_is_noop() {
        let (e0, e1) = (
            Executor::Vcpu(VcpuId::new(0)),
            Executor::Vcpu(VcpuId::new(1)),
        );
        let running = Phase::Running(Running::new(BTreeSet::from([e0, e1])));
        let Step::Continue(phase, actions) = step(running.clone(), Event::StoppingTimeout) else {
            panic!("timeout in Running must continue");
        };
        assert_eq!((&phase, actions.is_empty()), (&running, true));

        let reset = StopCause::Guest(GuestExitEvent::Reset);
        let Step::Continue(phase, actions) = step(phase, Event::Stop(reset.clone())) else {
            panic!("stop must enter Stopping");
        };
        assert_eq!(actions, vec![Action::ExitAll, Action::ArmStoppingTimer]);

        let ex0 = Event::Exited {
            executor: e0,
            panicked: false,
        };
        let Step::Continue(phase, a1) = step(phase, ex0.clone()) else {
            panic!()
        };
        let Step::Continue(phase, a2) = step(phase, ex0) else {
            panic!()
        };
        assert!(a1.is_empty() && a2.is_empty());
        let Phase::Stopping(ref s) = phase else {
            panic!()
        };
        assert_eq!(
            (s.pending(), s.facts()),
            (&BTreeSet::from([e1]), &ExitFacts::from(reset.clone()))
        );

        let Step::Finished(Finished::AllExited(facts, _)) = step(
            phase,
            Event::Exited {
                executor: e1,
                panicked: false,
            },
        ) else {
            panic!("last exit must finish");
        };
        assert_eq!(facts, ExitFacts::from(reset));
    }
}

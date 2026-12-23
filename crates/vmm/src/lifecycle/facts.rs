//! Pure exit-fact accumulation and process exit-code derivation.
//!
//! [`ExitFacts`] forms a finite join-semilattice under [`ExitFacts::merge`]:
//! - Commutativity: `a.merge(b) == b.merge(a)`
//! - Associativity: `a.merge(b).merge(c) == a.merge(b.merge(c))`
//! - Idempotence: `a.merge(a) == a`
//! - Identity: `a.merge(ExitFacts::default()) == a`
//!
//! Because merging is order-independent, concurrent host stop triggers, guest exit events, and
//! executor faults always converge to the same final [`ExitFacts`] regardless of arrival order.

use std::collections::BTreeSet;

use primitive::{FunctionPath, VcpuId};

/// POSIX termination signals handled by the VMM control plane.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum HostSignal {
    Int,
    Term,
    Hup,
}

/// Host-initiated control-plane stop triggers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum HostStopTrigger {
    ShutdownVmm,
    PowerOffVm,
    Signal(HostSignal),
}

/// Guest-initiated termination events observed from vCPU or chipset exits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum GuestExitEvent {
    Poweroff,
    Reset,
    TripleFault,
    Crash,
}

/// A thread that may use guest memory, so that the memory stays mapped until it has exited.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Executor {
    Vcpu(VcpuId),
    /// Serves the device at this place in the PCI topology.
    Worker(FunctionPath),
}

/// Runtime or teardown faults recorded during VMM execution or stopping.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum FaultFact {
    SpawnFailed(Executor),
    VcpuBindFailed {
        vcpu: VcpuId,
    },
    VcpuRunFailed {
        vcpu: VcpuId,
        errno: i32,
    },
    /// Its clock could not be stopped to park, or set to go on.
    VcpuParkFailed {
        vcpu: VcpuId,
        errno: i32,
    },
    VcpuFailEntry {
        vcpu: VcpuId,
        reason: u64,
    },
    VcpuInternalError {
        vcpu: VcpuId,
    },
    VcpuUnhandledExit {
        vcpu: VcpuId,
        reason: String,
    },
    ExecutorPanicked(Executor),
    ExecutorExitedEarly(Executor),
    StoppingTimeout {
        lagging: BTreeSet<Executor>,
    },
}

/// Single stop cause entering the lifecycle decision layer.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum StopCause {
    Host(HostStopTrigger),
    Guest(GuestExitEvent),
    Fault(FaultFact),
}

/// Order-independent collection of all host triggers, guest events, and faults observed before exit.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ExitFacts {
    pub host_triggers: BTreeSet<HostStopTrigger>,
    pub guest_events: BTreeSet<GuestExitEvent>,
    pub faults: BTreeSet<FaultFact>,
}

impl ExitFacts {
    /// Returns a new [`ExitFacts`] with `cause` inserted into its corresponding set.
    pub(crate) fn with(mut self, cause: StopCause) -> Self {
        match cause {
            StopCause::Host(trigger) => {
                self.host_triggers.insert(trigger);
            }
            StopCause::Guest(event) => {
                self.guest_events.insert(event);
            }
            StopCause::Fault(fault) => {
                self.faults.insert(fault);
            }
        }
        self
    }

    /// Returns the set-union join of `self` and `other`.
    pub(crate) fn merge(mut self, other: ExitFacts) -> Self {
        self.host_triggers.extend(other.host_triggers);
        self.guest_events.extend(other.guest_events);
        self.faults.extend(other.faults);
        self
    }
}

impl From<StopCause> for ExitFacts {
    fn from(cause: StopCause) -> Self {
        Self::default().with(cause)
    }
}

impl FromIterator<StopCause> for ExitFacts {
    fn from_iter<I: IntoIterator<Item = StopCause>>(causes: I) -> Self {
        causes.into_iter().fold(Self::default(), Self::with)
    }
}

/// Derives the VMM process exit code from the converged [`ExitFacts`].
///
/// Guest exit events and host stop triggers alone represent clean exits (`0`); any recorded
/// [`FaultFact`] produces a non-zero exit code (`1`).
pub(crate) fn derive_exit_code(facts: &ExitFacts) -> u8 {
    if facts.faults.is_empty() { 0 } else { 1 }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use primitive::{DevFn, FunctionPath, VcpuId};
    use proptest::prelude::*;

    use super::{
        Executor, ExitFacts, FaultFact, GuestExitEvent, HostSignal, HostStopTrigger, StopCause,
        derive_exit_code,
    };

    fn vcpu_id_strategy() -> impl Strategy<Value = VcpuId> {
        (0u32..3).prop_map(VcpuId::new)
    }

    fn executor_strategy() -> impl Strategy<Value = Executor> {
        prop_oneof![
            vcpu_id_strategy().prop_map(Executor::Vcpu),
            (8..10_u8)
                .prop_map(|raw| Executor::Worker(FunctionPath::on_root_bus(DevFn::from_raw(raw)))),
        ]
    }

    fn stop_cause_strategy() -> impl Strategy<Value = StopCause> {
        prop_oneof![
            Just(StopCause::Host(HostStopTrigger::ShutdownVmm)),
            Just(StopCause::Host(HostStopTrigger::PowerOffVm)),
            Just(StopCause::Host(HostStopTrigger::Signal(HostSignal::Int))),
            Just(StopCause::Host(HostStopTrigger::Signal(HostSignal::Term))),
            Just(StopCause::Host(HostStopTrigger::Signal(HostSignal::Hup))),
            Just(StopCause::Guest(GuestExitEvent::Poweroff)),
            Just(StopCause::Guest(GuestExitEvent::Reset)),
            Just(StopCause::Guest(GuestExitEvent::TripleFault)),
            Just(StopCause::Guest(GuestExitEvent::Crash)),
            vcpu_id_strategy()
                .prop_map(|vcpu| StopCause::Fault(FaultFact::VcpuInternalError { vcpu })),
            vcpu_id_strategy().prop_map(|vcpu| {
                StopCause::Fault(FaultFact::VcpuRunFailed {
                    vcpu,
                    errno: libc::EINVAL,
                })
            }),
            executor_strategy().prop_map(|e| StopCause::Fault(FaultFact::ExecutorPanicked(e))),
            executor_strategy().prop_map(|e| StopCause::Fault(FaultFact::ExecutorExitedEarly(e))),
            prop::collection::btree_set(executor_strategy(), 1..=3)
                .prop_map(|lagging| StopCause::Fault(FaultFact::StoppingTimeout { lagging })),
        ]
    }

    fn exit_facts_strategy() -> impl Strategy<Value = ExitFacts> {
        prop::collection::vec(stop_cause_strategy(), 0..8).prop_map(|causes| {
            causes
                .into_iter()
                .fold(ExitFacts::default(), ExitFacts::with)
        })
    }

    proptest! {
        #[test]
        fn merge_satisfies_join_semilattice_laws(
            a in exit_facts_strategy(),
            b in exit_facts_strategy(),
            c in exit_facts_strategy(),
        ) {
            // Commutativity
            prop_assert_eq!(a.clone().merge(b.clone()), b.clone().merge(a.clone()));
            // Associativity
            prop_assert_eq!(
                a.clone().merge(b.clone()).merge(c.clone()),
                a.clone().merge(b.merge(c)),
            );
            // Idempotence
            prop_assert_eq!(a.clone().merge(a.clone()), a.clone());
            // Identity
            prop_assert_eq!(a.clone().merge(ExitFacts::default()), a.clone());
            prop_assert_eq!(ExitFacts::default().merge(a.clone()), a);
        }

        #[test]
        fn fold_with_is_order_independent(
            (orig, shuffled) in prop::collection::vec(stop_cause_strategy(), 0..12)
                .prop_flat_map(|v| (Just(v.clone()), Just(v).prop_shuffle()))
        ) {
            let lhs = orig.into_iter().fold(ExitFacts::default(), ExitFacts::with);
            let rhs = shuffled.into_iter().fold(ExitFacts::default(), ExitFacts::with);
            prop_assert_eq!(lhs, rhs);
        }
    }

    #[test]
    fn derive_exit_code_is_zero_without_faults_and_one_with_faults() {
        assert_eq!(derive_exit_code(&ExitFacts::default()), 0);

        let clean = ExitFacts::from(StopCause::Host(HostStopTrigger::ShutdownVmm))
            .with(StopCause::Guest(GuestExitEvent::Reset));
        assert_eq!(derive_exit_code(&clean), 0);

        let with_fault = clean.with(StopCause::Fault(FaultFact::StoppingTimeout {
            lagging: BTreeSet::from([Executor::Vcpu(VcpuId::new(0))]),
        }));
        assert_eq!(derive_exit_code(&with_fault), 1);
    }
}

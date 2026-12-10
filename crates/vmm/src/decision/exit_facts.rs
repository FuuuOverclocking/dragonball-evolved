//! Order-independent exit-fact join-semilattice (`ExitFacts`).
//!
//! Concurrent host triggers, guest exit events, and runtime/teardown faults merge via set union
//! (commutative, associative, idempotent), ensuring the final exit report, `ErrorHeld` decision,
//! and process exit status do not depend on thread scheduling order.

use std::collections::BTreeSet;
use std::fmt;

use primitive::VcpuId;

/// Control-plane requests or host signals that initiated or escalated teardown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum HostStopTrigger {
    ShutdownRequested,
}

/// Guest-initiated system exit events observed on vCPUs or legacy platform ports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum GuestExitEvent {
    PowerOff,
    Reboot,
    TripleFault,
    Crash,
}

/// Runtime or teardown faults accumulated before or during `Vmm::Stopping`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum FaultFact {
    VcpuRunError { vcpu: VcpuId, message: String },
    InternalFault(String),
    StoppingTimeout,
}

/// Structured, finite join-semilattice of all exit-relevant facts observed for a VM instance.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ExitFacts {
    pub(crate) host_triggers: BTreeSet<HostStopTrigger>,
    pub(crate) guest_events: BTreeSet<GuestExitEvent>,
    pub(crate) faults: BTreeSet<FaultFact>,
}

impl ExitFacts {
    pub(crate) fn with_host_trigger(trigger: HostStopTrigger) -> Self {
        let mut facts = Self::default();
        facts.host_triggers.insert(trigger);
        facts
    }

    pub(crate) fn with_guest_event(event: GuestExitEvent) -> Self {
        let mut facts = Self::default();
        facts.guest_events.insert(event);
        facts
    }

    pub(crate) fn with_fault(fault: FaultFact) -> Self {
        let mut facts = Self::default();
        facts.faults.insert(fault);
        facts
    }

    /// Joins `other` into `self` in place (`self = self ∪ other`).
    pub(crate) fn merge(&mut self, other: Self) {
        self.host_triggers.extend(other.host_triggers);
        self.guest_events.extend(other.guest_events);
        self.faults.extend(other.faults);
    }

    /// Pure join operation returning `self ∪ other`.
    #[cfg(test)]
    pub(crate) fn merged(mut self, other: Self) -> Self {
        self.merge(other);
        self
    }

    /// Returns `true` if any runtime/teardown fault or abnormal guest crash/triple-fault occurred.
    pub(crate) fn is_abnormal(&self) -> bool {
        !self.faults.is_empty()
            || self.guest_events.contains(&GuestExitEvent::TripleFault)
            || self.guest_events.contains(&GuestExitEvent::Crash)
    }

    /// Decides whether the VMM should freeze in `Vmm::ErrorHeld` instead of tearing down and
    /// exiting. Explicit host shutdown always releases or bypasses `ErrorHeld`.
    pub(crate) fn should_error_hold(&self, error_hold_enabled: bool) -> bool {
        error_hold_enabled
            && self.is_abnormal()
            && !self
                .host_triggers
                .contains(&HostStopTrigger::ShutdownRequested)
    }

    /// Derives the deterministic VMM exit outcome from the accumulated facts.
    pub(crate) fn derive_exit_result(&self) -> Result<(), String> {
        if self.is_abnormal() {
            Err(format!("abnormal VMM exit: {self}"))
        } else {
            Ok(())
        }
    }
}

impl fmt::Display for ExitFacts {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "host_triggers={:?}, guest_events={:?}, faults={:?}",
            self.host_triggers, self.guest_events, self.faults
        )
    }
}

#[cfg(test)]
mod tests {
    use primitive::VcpuId;
    use proptest::collection::btree_set;
    use proptest::prelude::*;

    use super::{ExitFacts, FaultFact, GuestExitEvent, HostStopTrigger};

    fn arb_host_trigger() -> impl Strategy<Value = HostStopTrigger> {
        Just(HostStopTrigger::ShutdownRequested)
    }

    fn arb_guest_event() -> impl Strategy<Value = GuestExitEvent> {
        prop_oneof![
            Just(GuestExitEvent::PowerOff),
            Just(GuestExitEvent::Reboot),
            Just(GuestExitEvent::TripleFault),
            Just(GuestExitEvent::Crash),
        ]
    }

    fn arb_fault() -> impl Strategy<Value = FaultFact> {
        prop_oneof![
            (0u32..4, "[a-z]{1,8}").prop_map(|(id, message)| FaultFact::VcpuRunError {
                vcpu: VcpuId::new(id),
                message,
            }),
            "[a-z]{1,8}".prop_map(FaultFact::InternalFault),
            Just(FaultFact::StoppingTimeout),
        ]
    }

    fn arb_exit_facts() -> impl Strategy<Value = ExitFacts> {
        (
            btree_set(arb_host_trigger(), 0..=1),
            btree_set(arb_guest_event(), 0..=4),
            btree_set(arb_fault(), 0..=4),
        )
            .prop_map(|(host_triggers, guest_events, faults)| ExitFacts {
                host_triggers,
                guest_events,
                faults,
            })
    }

    proptest! {
        #[test]
        fn exit_facts_merge_forms_a_join_semilattice(
            a in arb_exit_facts(),
            b in arb_exit_facts(),
            c in arb_exit_facts(),
        ) {
            // Commutativity: a ∪ b == b ∪ a.
            let ab = a.clone().merged(b.clone());
            let ba = b.clone().merged(a.clone());
            prop_assert_eq!(&ab, &ba);

            // Associativity: (a ∪ b) ∪ c == a ∪ (b ∪ c).
            let ab_c = ab.clone().merged(c.clone());
            let a_bc = a.clone().merged(b.clone().merged(c.clone()));
            prop_assert_eq!(&ab_c, &a_bc);

            // Idempotence: a ∪ a == a.
            let aa = a.clone().merged(a.clone());
            prop_assert_eq!(&aa, &a);

            // Derived outcomes are order-independent.
            prop_assert_eq!(ab.derive_exit_result(), ba.derive_exit_result());
            prop_assert_eq!(ab.should_error_hold(true), ba.should_error_hold(true));
            prop_assert_eq!(ab.should_error_hold(false), ba.should_error_hold(false));
        }

        #[test]
        fn shutdown_trigger_always_disables_error_hold(mut facts in arb_exit_facts()) {
            facts.host_triggers.insert(HostStopTrigger::ShutdownRequested);
            prop_assert!(!facts.should_error_hold(true));
        }
    }

    #[test]
    fn clean_reboot_and_poweroff_return_ok_while_triple_fault_or_timeout_fail() {
        let mut clean = ExitFacts::with_guest_event(GuestExitEvent::Reboot);
        clean.merge(ExitFacts::with_host_trigger(
            HostStopTrigger::ShutdownRequested,
        ));
        assert!(clean.derive_exit_result().is_ok());

        let tf = ExitFacts::with_guest_event(GuestExitEvent::TripleFault);
        assert!(tf.is_abnormal());
        assert!(tf.should_error_hold(true));
        assert!(!tf.should_error_hold(false));
        assert!(tf.derive_exit_result().is_err());

        let mut mixed = ExitFacts::with_guest_event(GuestExitEvent::PowerOff);
        mixed.merge(ExitFacts::with_fault(FaultFact::StoppingTimeout));
        assert!(mixed.derive_exit_result().is_err());
    }
}

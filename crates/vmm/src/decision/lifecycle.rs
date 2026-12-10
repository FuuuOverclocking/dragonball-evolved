//! Exhaustive lifecycle admission table and external `api::instance_info::VmState` projection.
//!
//! All state-to-operation checks live in [`admit`] so handlers never duplicate ad-hoc
//! `if state == ...` branches.

use api::instance_info::VmState;

/// Pure summary of the nested `Vmm` / `Guest` lifecycle state (see `docs/lifecycle.md`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StateSummary {
    Configuring,
    Importing,
    Owned {
        guest: GuestSummary,
        has_ever_run: bool,
        pending_retires: usize,
    },
    Stopping,
    ErrorHeld,
}

/// Pure summary of the inner `Guest` execution state inside `Vmm::Owned`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GuestSummary {
    Paused,
    Running,
    Busy(BusyKind),
}

/// Machine-wide mutually exclusive transitions that remain within `Vmm::Owned`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BusyKind {
    Pausing,
}

/// Control-plane and internal lifecycle operation kinds checked by [`admit`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OpKind {
    EditConfig,
    Build,
    Start,
    #[allow(
        dead_code,
        reason = "exercised in lifecycle tests until Pause/Resume API routes are exposed"
    )]
    Pause,
    #[allow(
        dead_code,
        reason = "exercised in lifecycle tests until Pause/Resume API routes are exposed"
    )]
    Resume,
    GetInstanceInfo,
    UpdateLogger,
    HandoverState,
    ShutdownVmm,
}

/// Pure admission decision returned by [`admit`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Admit {
    ApplyConfig,
    BuildPaused,
    BuildAndStart,
    StartOrResume,
    BeginPause,
    Noop,
    QueryInfo,
    ApplyLogger,
    PreemptToStop,
    ExitImmediately,
}

/// Deterministic rejection returned by [`admit`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub(crate) enum RejectReason {
    #[error("operation {op:?} is not allowed in state {state:?}")]
    InvalidState { op: OpKind, state: StateSummary },
    #[error("{0}")]
    Unsupported(&'static str),
}

/// Single exhaustive pure admission table `(StateSummary, OpKind) -> Result<Admit, RejectReason>`.
pub(crate) const fn admit(state: StateSummary, op: OpKind) -> Result<Admit, RejectReason> {
    match op {
        OpKind::GetInstanceInfo => Ok(Admit::QueryInfo),
        OpKind::UpdateLogger => Ok(Admit::ApplyLogger),
        OpKind::ShutdownVmm => match state {
            StateSummary::Configuring | StateSummary::Importing => Ok(Admit::ExitImmediately),
            StateSummary::Owned { .. } | StateSummary::Stopping | StateSummary::ErrorHeld => {
                Ok(Admit::PreemptToStop)
            }
        },
        OpKind::HandoverState => Err(RejectReason::Unsupported(
            "live-upgrade handover is not yet implemented",
        )),
        OpKind::EditConfig => match state {
            StateSummary::Configuring => Ok(Admit::ApplyConfig),
            _ => Err(RejectReason::InvalidState { op, state }),
        },
        OpKind::Build => match state {
            StateSummary::Configuring => Ok(Admit::BuildPaused),
            _ => Err(RejectReason::InvalidState { op, state }),
        },
        OpKind::Start => match state {
            StateSummary::Configuring => Ok(Admit::BuildAndStart),
            StateSummary::Owned {
                guest: GuestSummary::Paused,
                ..
            } => Ok(Admit::StartOrResume),
            _ => Err(RejectReason::InvalidState { op, state }),
        },
        OpKind::Pause => match state {
            StateSummary::Owned {
                guest: GuestSummary::Running,
                ..
            } => Ok(Admit::BeginPause),
            StateSummary::Owned {
                guest: GuestSummary::Paused,
                ..
            } => Ok(Admit::Noop),
            _ => Err(RejectReason::InvalidState { op, state }),
        },
        OpKind::Resume => match state {
            StateSummary::Owned {
                guest: GuestSummary::Paused,
                ..
            } => Ok(Admit::StartOrResume),
            StateSummary::Owned {
                guest: GuestSummary::Running,
                ..
            } => Ok(Admit::Noop),
            _ => Err(RejectReason::InvalidState { op, state }),
        },
    }
}

/// Pure quiesce completion predicate required before minting `AllParked` and entering `Paused`.
pub(crate) const fn can_complete_pause(
    all_vcpus_parked: bool,
    chardev_quiesced: bool,
    pending_retires: usize,
) -> bool {
    all_vcpus_parked && chardev_quiesced && pending_retires == 0
}

/// Projects the internal nested lifecycle summary onto the external `api::instance_info::VmState`.
pub(crate) const fn project_api_vm_state(state: StateSummary) -> VmState {
    match state {
        StateSummary::Configuring | StateSummary::Importing => VmState::Configuring,
        StateSummary::Owned {
            guest: GuestSummary::Paused,
            has_ever_run: false,
            ..
        } => VmState::Built,
        StateSummary::Owned {
            guest: GuestSummary::Paused,
            has_ever_run: true,
            ..
        } => VmState::Paused,
        StateSummary::Owned {
            guest: GuestSummary::Running,
            ..
        } => VmState::Running,
        StateSummary::Owned {
            guest: GuestSummary::Busy(BusyKind::Pausing),
            ..
        } => VmState::Pausing,
        StateSummary::Stopping => VmState::Stopping,
        StateSummary::ErrorHeld => VmState::Paused,
    }
}

#[cfg(test)]
mod tests {
    use api::instance_info::VmState;
    use proptest::prelude::*;

    use super::{
        Admit, BusyKind, GuestSummary, OpKind, RejectReason, StateSummary, admit,
        can_complete_pause, project_api_vm_state,
    };

    fn arb_state() -> impl Strategy<Value = StateSummary> {
        prop_oneof![
            Just(StateSummary::Configuring),
            Just(StateSummary::Importing),
            (
                prop_oneof![
                    Just(GuestSummary::Paused),
                    Just(GuestSummary::Running),
                    Just(GuestSummary::Busy(BusyKind::Pausing)),
                ],
                any::<bool>(),
                0usize..4,
            )
                .prop_map(|(guest, has_ever_run, pending_retires)| {
                    StateSummary::Owned {
                        guest,
                        has_ever_run,
                        pending_retires,
                    }
                }),
            Just(StateSummary::Stopping),
            Just(StateSummary::ErrorHeld),
        ]
    }

    fn arb_op() -> impl Strategy<Value = OpKind> {
        prop_oneof![
            Just(OpKind::EditConfig),
            Just(OpKind::Build),
            Just(OpKind::Start),
            Just(OpKind::Pause),
            Just(OpKind::Resume),
            Just(OpKind::GetInstanceInfo),
            Just(OpKind::UpdateLogger),
            Just(OpKind::HandoverState),
            Just(OpKind::ShutdownVmm),
        ]
    }

    proptest! {
        #[test]
        fn shutdown_info_and_logger_are_always_admitted(state in arb_state()) {
            prop_assert!(admit(state, OpKind::ShutdownVmm).is_ok());
            prop_assert_eq!(admit(state, OpKind::GetInstanceInfo), Ok(Admit::QueryInfo));
            prop_assert_eq!(admit(state, OpKind::UpdateLogger), Ok(Admit::ApplyLogger));
        }

        #[test]
        fn config_edits_and_build_only_admitted_in_configuring(state in arb_state()) {
            let expected_ok = matches!(state, StateSummary::Configuring);
            prop_assert_eq!(admit(state, OpKind::EditConfig).is_ok(), expected_ok);
            prop_assert_eq!(admit(state, OpKind::Build).is_ok(), expected_ok);
        }

        #[test]
        fn busy_pausing_rejects_mutating_guest_ops_except_shutdown(
            has_ever_run in any::<bool>(),
            pending_retires in 0usize..4,
            op in arb_op(),
        ) {
            let state = StateSummary::Owned {
                guest: GuestSummary::Busy(BusyKind::Pausing),
                has_ever_run,
                pending_retires,
            };
            match op {
                OpKind::GetInstanceInfo | OpKind::UpdateLogger | OpKind::ShutdownVmm => {
                    prop_assert!(admit(state, op).is_ok());
                }
                _ => {
                    prop_assert!(admit(state, op).is_err());
                }
            }
        }

        #[test]
        fn pause_completion_requires_zero_pending_retires(
            vcpus in any::<bool>(),
            chardev in any::<bool>(),
            retires in 0usize..8,
        ) {
            let ready = can_complete_pause(vcpus, chardev, retires);
            if retires > 0 {
                prop_assert!(!ready);
            }
            prop_assert_eq!(ready, vcpus && chardev && retires == 0);
        }
    }

    #[test]
    fn projects_built_vs_paused_at_api_boundary() {
        assert_eq!(
            project_api_vm_state(StateSummary::Owned {
                guest: GuestSummary::Paused,
                has_ever_run: false,
                pending_retires: 0,
            }),
            VmState::Built
        );
        assert_eq!(
            project_api_vm_state(StateSummary::Owned {
                guest: GuestSummary::Paused,
                has_ever_run: true,
                pending_retires: 0,
            }),
            VmState::Paused
        );
        assert_eq!(
            admit(StateSummary::Configuring, OpKind::HandoverState),
            Err(RejectReason::Unsupported(
                "live-upgrade handover is not yet implemented"
            ))
        );
    }
}

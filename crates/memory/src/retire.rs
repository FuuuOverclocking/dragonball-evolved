//! Pure retirement convergence state machine for revoking guest memory regions and blocks.
//!
//! # Correspondence to `docs/specs/q5/Q5Retire.tla` (`QSBRLeaseOrderedObs`)
//!
//! | Rust transition / event | TLA+ action / predicate |
//! | :--- | :--- |
//! | [`begin`] (`Action::PublishWithout`, `Action::Revoke`, `Action::StartGracePeriod`) | `BeginRetire(b)` |
//! | [`Fact::Revoked`] | `RevokeProj(b)` |
//! | [`Fact::GracePeriodPassed`] -> [`Action::PollLeases`] | `GracePassed(b)` holds |
//! | [`Fact::LeasesDrained`] (only after `GracePeriodPassed`) | `ObserveDrained(b)` (`QSBRLeaseOrderedObs`) |
//! | [`Action::CommitDiscard`] + [`Fact::Discarded`] | `CommitDiscard(b)` |
//! | [`Fact::Abort`] / [`Fact::RevokeFailed`] -> `Restore` + `RepublishWith` | `Rollback(b)` |
//! | [`Action::ReplyCompleted`] | `ReplyGuest(b)` |
//!
//! Enforcing that [`Fact::LeasesDrained`] is rejected while in [`GraceProgress::Waiting`]
//! directly encodes the ordering fix verified by `SplitEarly.cfg` (counterexample) and
//! `SplitOrdered.cfg` / `LivenessOrdered.cfg` (passed).

use std::collections::BTreeSet;

use crate::id::RegionId;

/// External memory projection that must be revoked before crossing the retire commit point.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Projection {
    Kvm,
    Dma,
    VhostUser,
}

/// Guest-visible semantics declared by the owning device for accesses violating retirement.
///
/// Note: `ReadZero` (`MAP_FIXED` overlay) and `Atomic` (vCPU inhibition) are deferred until
/// shared-memory windows (`virtiofs` DAX, `virtio-gpu` blobs, `SHMEM_MAP`) enter scope.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnViolation {
    /// Delete the KVM memslot so violating guest accesses trap to userspace MMIO handling.
    Trap,
}

/// Target range being retired by a device or control-plane operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetireTarget {
    VirtioMemBlocks {
        region: RegionId,
        first_block: u64,
        count: u64,
    },
    Region(RegionId),
}

/// Pure-data request submitted by a device to initiate retirement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetireRequest {
    pub target: RetireTarget,
    pub projections: BTreeSet<Projection>,
    pub on_violation: OnViolation,
}

/// Ordered progression of the in-process discard barrier (QSBR grace period then lease draining).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GraceProgress {
    /// Waiting for the QSBR grace period to finish; lease observations are not yet stable.
    Waiting,
    /// Grace period has passed; waiting for target leases to reach zero.
    LeasesPending,
    /// Both grace period and lease draining have completed.
    LeasesDrained,
}

/// State of a single retirement operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RetireState {
    Retiring {
        target: RetireTarget,
        pending: BTreeSet<Projection>,
        revoked: BTreeSet<Projection>,
        grace: GraceProgress,
    },
    Committing {
        target: RetireTarget,
    },
    Completed {
        target: RetireTarget,
    },
    RolledBack {
        target: RetireTarget,
    },
}

/// Discriminant label of [`RetireState`] for error reporting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetireStateKind {
    Retiring,
    Committing,
    Completed,
    RolledBack,
}

impl RetireState {
    /// Returns the coarse state variant of `self`.
    pub const fn kind(&self) -> RetireStateKind {
        match self {
            Self::Retiring { .. } => RetireStateKind::Retiring,
            Self::Committing { .. } => RetireStateKind::Committing,
            Self::Completed { .. } => RetireStateKind::Completed,
            Self::RolledBack { .. } => RetireStateKind::RolledBack,
        }
    }
}

/// External event fed back to the pure decision layer by the shell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fact {
    Revoked(Projection),
    RevokeFailed(Projection),
    GracePeriodPassed,
    LeasesDrained,
    /// Policy timeout, cancellation, or conflict before the commit point.
    Abort,
    Discarded,
}

/// Side-effect command returned by [`begin`] and [`step`] for the shell to execute in order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    PublishWithout(RetireTarget),
    Revoke(Projection),
    StartGracePeriod,
    PollLeases,
    CommitDiscard(RetireTarget),
    ReplyCompleted,
    Restore(Projection),
    RepublishWith(RetireTarget),
    ReplyRejected,
}

/// Errors returned by [`step`] on protocol-order violations or invalid facts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum RetireError {
    #[error("observed LeasesDrained before GracePeriodPassed (unstable zero lease count)")]
    LeasesBeforeGrace,
    #[error("cannot abort retirement after crossing the discard commit point")]
    AbortAfterCommit,
    #[error("unexpected fact {fact:?} in state {state:?}")]
    UnexpectedFact { state: RetireStateKind, fact: Fact },
}

/// Initiates retirement: publishes a view excluding the target, dispatches projection revocations
/// in deterministic order, and starts a QSBR grace period.
pub fn begin(req: RetireRequest) -> (RetireState, Vec<Action>) {
    let mut actions = Vec::with_capacity(req.projections.len() + 2);
    actions.push(Action::PublishWithout(req.target));
    for &proj in &req.projections {
        actions.push(Action::Revoke(proj));
    }
    actions.push(Action::StartGracePeriod);

    let state = RetireState::Retiring {
        target: req.target,
        pending: req.projections,
        revoked: BTreeSet::new(),
        grace: GraceProgress::Waiting,
    };
    (state, actions)
}

/// Advances the pure retire state machine upon receiving one external [`Fact`].
pub fn step(state: RetireState, fact: Fact) -> Result<(RetireState, Vec<Action>), RetireError> {
    let kind = state.kind();
    match (state, fact) {
        (
            RetireState::Retiring {
                target,
                mut pending,
                mut revoked,
                grace,
            },
            Fact::Revoked(proj),
        ) => {
            if !pending.remove(&proj) {
                return Err(RetireError::UnexpectedFact { state: kind, fact });
            }
            revoked.insert(proj);
            Ok(maybe_commit(target, pending, revoked, grace, Vec::new()))
        }

        (
            RetireState::Retiring {
                target,
                pending,
                revoked,
                grace,
            },
            Fact::GracePeriodPassed,
        ) => {
            if grace != GraceProgress::Waiting {
                return Err(RetireError::UnexpectedFact { state: kind, fact });
            }
            let next = RetireState::Retiring {
                target,
                pending,
                revoked,
                grace: GraceProgress::LeasesPending,
            };
            Ok((next, vec![Action::PollLeases]))
        }

        (
            RetireState::Retiring {
                target,
                pending,
                revoked,
                grace,
            },
            Fact::LeasesDrained,
        ) => match grace {
            GraceProgress::Waiting => Err(RetireError::LeasesBeforeGrace),
            GraceProgress::LeasesPending => Ok(maybe_commit(
                target,
                pending,
                revoked,
                GraceProgress::LeasesDrained,
                Vec::new(),
            )),
            GraceProgress::LeasesDrained => Err(RetireError::UnexpectedFact { state: kind, fact }),
        },

        (
            RetireState::Retiring {
                target,
                pending,
                revoked,
                ..
            },
            Fact::RevokeFailed(proj),
        ) => {
            if !pending.contains(&proj) {
                return Err(RetireError::UnexpectedFact { state: kind, fact });
            }
            Ok(rollback(target, &revoked))
        }

        (
            RetireState::Retiring {
                target, revoked, ..
            },
            Fact::Abort,
        ) => Ok(rollback(target, &revoked)),

        (RetireState::Committing { target }, Fact::Discarded) => Ok((
            RetireState::Completed { target },
            vec![Action::ReplyCompleted],
        )),

        (RetireState::Committing { .. }, Fact::Abort) => Err(RetireError::AbortAfterCommit),

        (_, fact) => Err(RetireError::UnexpectedFact { state: kind, fact }),
    }
}

fn maybe_commit(
    target: RetireTarget,
    pending: BTreeSet<Projection>,
    revoked: BTreeSet<Projection>,
    grace: GraceProgress,
    mut actions: Vec<Action>,
) -> (RetireState, Vec<Action>) {
    if pending.is_empty() && grace == GraceProgress::LeasesDrained {
        actions.push(Action::CommitDiscard(target));
        (RetireState::Committing { target }, actions)
    } else {
        (
            RetireState::Retiring {
                target,
                pending,
                revoked,
                grace,
            },
            actions,
        )
    }
}

fn rollback(target: RetireTarget, revoked: &BTreeSet<Projection>) -> (RetireState, Vec<Action>) {
    // Restore projections in deterministic ascending order BEFORE republishing the view,
    // preserving invariant I4's add ordering.
    let mut actions = Vec::with_capacity(revoked.len() + 2);
    for &proj in revoked {
        actions.push(Action::Restore(proj));
    }
    actions.push(Action::RepublishWith(target));
    actions.push(Action::ReplyRejected);
    (RetireState::RolledBack { target }, actions)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use proptest::collection::vec;
    use proptest::strategy::{Just, Strategy};
    use proptest::{prop_assert, prop_assert_eq, prop_oneof, proptest};

    use super::{
        Action, Fact, OnViolation, Projection, RetireError, RetireRequest, RetireState,
        RetireTarget, begin, step,
    };
    use crate::id::RegionId;

    fn sample_target() -> RetireTarget {
        RetireTarget::VirtioMemBlocks {
            region: RegionId::new(1),
            first_block: 0,
            count: 1,
        }
    }

    fn all_projs() -> BTreeSet<Projection> {
        [Projection::Kvm, Projection::Dma, Projection::VhostUser]
            .into_iter()
            .collect()
    }

    #[test]
    fn rejects_leases_before_grace_and_abort_after_commit() {
        let target = sample_target();
        let (state, actions) = begin(RetireRequest {
            target,
            projections: [Projection::Kvm].into_iter().collect(),
            on_violation: OnViolation::Trap,
        });
        assert_eq!(
            actions,
            vec![
                Action::PublishWithout(target),
                Action::Revoke(Projection::Kvm),
                Action::StartGracePeriod,
            ]
        );

        // Mirrors TLA+ SplitEarly counterexample: LeasesDrained before GracePeriodPassed is rejected.
        assert_eq!(
            step(state.clone(), Fact::LeasesDrained),
            Err(RetireError::LeasesBeforeGrace)
        );

        let (state, actions) = step(state, Fact::Revoked(Projection::Kvm)).unwrap();
        assert!(actions.is_empty());
        let (state, actions) = step(state, Fact::GracePeriodPassed).unwrap();
        assert_eq!(actions, vec![Action::PollLeases]);
        let (state, actions) = step(state, Fact::LeasesDrained).unwrap();
        assert_eq!(actions, vec![Action::CommitDiscard(target)]);
        assert_eq!(state, RetireState::Committing { target });

        // Once Committing, Abort is forbidden.
        assert_eq!(
            step(state.clone(), Fact::Abort),
            Err(RetireError::AbortAfterCommit)
        );

        let (state, actions) = step(state, Fact::Discarded).unwrap();
        assert_eq!(state, RetireState::Completed { target });
        assert_eq!(actions, vec![Action::ReplyCompleted]);
    }

    #[test]
    fn empty_projections_still_requires_grace_then_leases() {
        let target = RetireTarget::Region(RegionId::new(3));
        let (state, actions) = begin(RetireRequest {
            target,
            projections: BTreeSet::new(),
            on_violation: OnViolation::Trap,
        });
        assert_eq!(
            actions,
            vec![Action::PublishWithout(target), Action::StartGracePeriod]
        );
        let (state, actions) = step(state, Fact::GracePeriodPassed).unwrap();
        assert_eq!(actions, vec![Action::PollLeases]);
        let (state, actions) = step(state, Fact::LeasesDrained).unwrap();
        assert_eq!(state, RetireState::Committing { target });
        assert_eq!(actions, vec![Action::CommitDiscard(target)]);
    }

    #[test]
    fn revoke_failed_restores_only_already_revoked_projections_before_republish() {
        let target = sample_target();
        let (state, _) = begin(RetireRequest {
            target,
            projections: all_projs(),
            on_violation: OnViolation::Trap,
        });
        let (state, _) = step(state, Fact::Revoked(Projection::VhostUser)).unwrap();
        let (state, _) = step(state, Fact::Revoked(Projection::Kvm)).unwrap();
        let (state, actions) = step(state, Fact::RevokeFailed(Projection::Dma)).unwrap();
        assert_eq!(state, RetireState::RolledBack { target });
        assert_eq!(
            actions,
            vec![
                Action::Restore(Projection::Kvm),
                Action::Restore(Projection::VhostUser),
                Action::RepublishWith(target),
                Action::ReplyRejected,
            ]
        );
    }

    fn proj_subset_strategy() -> impl Strategy<Value = BTreeSet<Projection>> {
        (
            proptest::bool::ANY,
            proptest::bool::ANY,
            proptest::bool::ANY,
        )
            .prop_map(|(k, d, v)| {
                let mut set = BTreeSet::new();
                if k {
                    set.insert(Projection::Kvm);
                }
                if d {
                    set.insert(Projection::Dma);
                }
                if v {
                    set.insert(Projection::VhostUser);
                }
                set
            })
    }

    fn proj_strategy() -> impl Strategy<Value = Projection> {
        prop_oneof![
            Just(Projection::Kvm),
            Just(Projection::Dma),
            Just(Projection::VhostUser),
        ]
    }

    fn fact_strategy() -> impl Strategy<Value = Fact> {
        prop_oneof![
            proj_strategy().prop_map(Fact::Revoked),
            proj_strategy().prop_map(Fact::RevokeFailed),
            Just(Fact::GracePeriodPassed),
            Just(Fact::LeasesDrained),
            Just(Fact::Abort),
            Just(Fact::Discarded),
        ]
    }

    proptest! {
        #[test]
        fn random_fact_sequences_preserve_commit_and_rollback_invariants(
            projs in proj_subset_strategy(),
            facts in vec(fact_strategy(), 0..32),
        ) {
            let target = sample_target();
            let (mut state, _) = begin(RetireRequest {
                target,
                projections: projs.clone(),
                on_violation: OnViolation::Trap,
            });

            let mut accepted_revoked = BTreeSet::new();
            let mut grace_step: Option<usize> = None;
            let mut leases_step: Option<usize> = None;
            let mut commit_count = 0usize;
            let mut step_idx = 0usize;

            for fact in facts {
                if let Ok((next, actions)) = step(state.clone(), fact) {
                    step_idx += 1;
                    match fact {
                        Fact::Revoked(p) => {
                            accepted_revoked.insert(p);
                        }
                        Fact::GracePeriodPassed => {
                            grace_step = Some(step_idx);
                        }
                        Fact::LeasesDrained => {
                            leases_step = Some(step_idx);
                        }
                        _ => {}
                    }

                    let had_commit_before = commit_count > 0;
                    for &action in &actions {
                        if matches!(action, Action::CommitDiscard(_)) {
                            commit_count += 1;
                            // (a) Before CommitDiscard: all projections revoked, and grace < leases.
                            prop_assert_eq!(&accepted_revoked, &projs);
                            prop_assert!(grace_step.is_some());
                            prop_assert!(leases_step.is_some());
                            prop_assert!(grace_step.unwrap() < leases_step.unwrap());
                        }
                        if had_commit_before {
                            // (b) Never roll back after CommitDiscard.
                            prop_assert!(!matches!(
                                action,
                                Action::Restore(_) | Action::RepublishWith(_) | Action::ReplyRejected
                            ));
                        }
                    }

                    if matches!(next, RetireState::RolledBack { .. }) {
                        // (c) Rollback restores the exact set of already-revoked projections in order (R2).
                        let restored: Vec<Projection> = actions
                            .iter()
                            .filter_map(|a| match *a {
                                Action::Restore(p) => Some(p),
                                _ => None,
                            })
                            .collect();
                        let expected: Vec<Projection> = accepted_revoked.iter().copied().collect();
                        prop_assert_eq!(&restored, &expected);
                        prop_assert_eq!(actions.len(), expected.len() + 2);
                        prop_assert_eq!(actions[expected.len()], Action::RepublishWith(target));
                        prop_assert_eq!(actions[expected.len() + 1], Action::ReplyRejected);
                    }

                    state = next;
                }
            }

            prop_assert!(commit_count <= 1);
        }

        #[test]
        fn any_valid_interleaving_reaches_completed(
            projs_and_order in proj_subset_strategy().prop_flat_map(|projs| {
                let mut events: Vec<Fact> = projs.iter().copied().map(Fact::Revoked).collect();
                events.push(Fact::GracePeriodPassed);
                events.push(Fact::LeasesDrained);
                (Just(projs), Just(events).prop_shuffle())
            })
        ) {
            let (projs, mut events) = projs_and_order;
            // Enforce GracePeriodPassed precedes LeasesDrained while preserving all other interleavings.
            let g_pos = events.iter().position(|&f| f == Fact::GracePeriodPassed).unwrap();
            let l_pos = events.iter().position(|&f| f == Fact::LeasesDrained).unwrap();
            if g_pos > l_pos {
                events.swap(g_pos, l_pos);
            }
            events.push(Fact::Discarded);

            let target = sample_target();
            let (mut state, _) = begin(RetireRequest {
                target,
                projections: projs,
                on_violation: OnViolation::Trap,
            });
            let mut last_action = None;
            for fact in events {
                let (next, actions) = step(state, fact).unwrap();
                if let Some(&act) = actions.last() {
                    last_action = Some(act);
                }
                state = next;
            }
            prop_assert_eq!(state, RetireState::Completed { target });
            prop_assert_eq!(last_action, Some(Action::ReplyCompleted));
        }
    }
}

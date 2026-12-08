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

//! Pure lifecycle admission and report convergence. No channels or host effects.

use std::collections::BTreeSet;

use api::boot::BootConfig;
use api::disk::DiskConfig;
use api::lifecycle::{LifecyclePolicy, SnapshotConfig};
use api::machine::ConsoleConfig;

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
pub struct VcpuId(pub u32);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RequestId(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Configuring,
    Importing,
    Owned(GuestPhase),
    Stopping,
    ErrorHeld,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuestPhase {
    Running,
    Paused,
    Busy(BusyKind),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BusyKind {
    Pausing,
    Snapshotting,
    Freezing,
}

impl From<Phase> for api::instance_info::VmmState {
    fn from(phase: Phase) -> Self {
        match phase {
            Phase::Configuring => Self::Configuring,
            Phase::Importing => Self::Importing,
            Phase::Owned(guest) => Self::Owned {
                guest: guest.into(),
            },
            Phase::Stopping => Self::Stopping,
            Phase::ErrorHeld => Self::ErrorHeld,
        }
    }
}

impl From<GuestPhase> for api::instance_info::GuestState {
    fn from(guest: GuestPhase) -> Self {
        match guest {
            GuestPhase::Running => Self::Running,
            GuestPhase::Paused => Self::Paused,
            GuestPhase::Busy(kind) => Self::Busy {
                operation: kind.into(),
            },
        }
    }
}

impl From<BusyKind> for api::instance_info::BusyOperation {
    fn from(kind: BusyKind) -> Self {
        match kind {
            BusyKind::Pausing => Self::Pausing,
            BusyKind::Snapshotting => Self::Snapshotting,
            BusyKind::Freezing => Self::Freezing,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Op {
    Configure(ConfigEdit),
    SetLifecyclePolicy(LifecyclePolicy),
    Build,
    Start,
    Pause,
    Resume,
    SaveSnapshot(SnapshotConfig),
    RestoreSnapshot(SnapshotConfig),
    PressPowerButton,
    PowerOffVm,
    ShutdownVmm,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigEdit {
    SetCpus(u32),
    SetMemoryMib(u32),
    SetConsole(ConsoleConfig),
    SetBoot(BootConfig),
    AddDisk(DiskConfig),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VcpuReport {
    Parked,
    Event(GuestExitEvent),
    Fault(VcpuFault),
    Exited,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Input {
    Op(RequestId, Op),
    Vcpu(VcpuId, VcpuReport),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum GuestExitEvent {
    Reset,
    PowerOff,
    Crash,
}

/// Host signals currently enter through ShutdownVmm, just like API shutdown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum HostStopTrigger {
    PowerOffVm,
    ShutdownVmm,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum VcpuFault {
    FailEntry(u64),
    InternalError(u32),
    RunErrno(i32),
    UnhandledExit(u32),
    ThreadGone,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum FaultFact {
    Vcpu { vcpu: VcpuId, fault: VcpuFault },
    Backend { id: String, message: String },
    Worker { id: String, message: String },
    Task { message: String },
    PauseTimeout,
    StoppingTimeout,
    InconsistentState { message: String },
}

/// A finite join-semilattice: union is associative, commutative and idempotent.
/// Ordering only makes diagnostics deterministic; no fact replaces another.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExitFacts {
    pub host_triggers: BTreeSet<HostStopTrigger>,
    pub guest_events: BTreeSet<GuestExitEvent>,
    pub faults: BTreeSet<FaultFact>,
}

impl ExitFacts {
    pub fn merge(mut self, other: Self) -> Self {
        self.host_triggers.extend(other.host_triggers);
        self.guest_events.extend(other.guest_events);
        self.faults.extend(other.faults);
        self
    }

    /// Expected thread exits add no fault. Unexpected exits are ThreadGone.
    pub fn from_vcpu_report(vcpu: VcpuId, report: VcpuReport) -> Self {
        match report {
            VcpuReport::Event(event) => event.into(),
            VcpuReport::Fault(fault) => FaultFact::Vcpu { vcpu, fault }.into(),
            VcpuReport::Parked | VcpuReport::Exited => Self::default(),
        }
    }
}

impl From<HostStopTrigger> for ExitFacts {
    fn from(trigger: HostStopTrigger) -> Self {
        Self {
            host_triggers: [trigger].into(),
            ..Self::default()
        }
    }
}

impl From<GuestExitEvent> for ExitFacts {
    fn from(event: GuestExitEvent) -> Self {
        Self {
            guest_events: [event].into(),
            ..Self::default()
        }
    }
}

impl From<FaultFact> for ExitFacts {
    fn from(fault: FaultFact) -> Self {
        Self {
            faults: [fault].into(),
            ..Self::default()
        }
    }
}

pub fn should_error_hold(facts: &ExitFacts, policy: &LifecyclePolicy) -> bool {
    policy.error_hold
        && (!facts.faults.is_empty() || facts.guest_events.contains(&GuestExitEvent::Crash))
}

pub fn derive_exit_code(facts: &ExitFacts) -> i32 {
    if !facts.faults.is_empty() || facts.guest_events.contains(&GuestExitEvent::Crash) {
        1
    } else {
        0
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum ResourceId {
    Vcpu(VcpuId),
    Device(String),
    Pit,
    Task(u64),
}

/// Completion is reported data, not a proof of actual parking, draining or joining.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResourceReport {
    Observed(ExitFacts),
    Completed(ExitFacts),
}

/// Shared pause/freeze/stop bookkeeping, with phase-specific reports supplied by
/// the shell. Membership survives completion so late facts are still retained.
/// Unknown identities are ignored. Reports commute and are idempotent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Convergence {
    members: BTreeSet<ResourceId>,
    awaiting: BTreeSet<ResourceId>,
    facts: ExitFacts,
}

impl Convergence {
    pub fn new(members: BTreeSet<ResourceId>, facts: ExitFacts) -> Self {
        Self {
            awaiting: members.clone(),
            members,
            facts,
        }
    }

    pub fn record(mut self, resource: ResourceId, report: ResourceReport) -> Self {
        if !self.members.contains(&resource) {
            return self;
        }
        let facts = match report {
            ResourceReport::Observed(facts) => facts,
            ResourceReport::Completed(facts) => {
                self.awaiting.remove(&resource);
                facts
            }
        };
        self.merge_facts(facts)
    }

    /// Records process-wide triggers and faults, such as policy timeouts.
    pub fn merge_facts(mut self, facts: ExitFacts) -> Self {
        self.facts = self.facts.merge(facts);
        self
    }

    pub fn members(&self) -> &BTreeSet<ResourceId> {
        &self.members
    }

    pub fn awaiting(&self) -> &BTreeSet<ResourceId> {
        &self.awaiting
    }

    pub fn facts(&self) -> &ExitFacts {
        &self.facts
    }

    /// Only a data predicate. The shell must establish its own completion proof.
    pub fn is_complete(&self) -> bool {
        self.awaiting.is_empty()
    }

    pub fn into_facts(self) -> ExitFacts {
        self.facts
    }
}

pub mod rules {
    use api::lifecycle::{LifecyclePolicy, SnapshotConfig};

    use super::{BusyKind, ConfigEdit, GuestPhase, HostStopTrigger, Op, Phase};

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Rejection {
        NotOwned,
        RequiresOwned,
        AlreadyOwned,
        ConfigFrozen,
        Importing,
        Busy,
        UseResume,
        ShuttingDown,
        ErrorHeld,
        RequiresPaused,
        RequiresRunning,
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum Action {
        Edit(ConfigEdit),
        SetLifecyclePolicy(LifecyclePolicy),
        /// Build finishes in Owned/Paused with no retained startup origin.
        Build,
        /// Configuring-only build-and-run shortcut.
        Start,
        Restore(SnapshotConfig),
        Pause,
        JoinPause,
        Resume,
        Save(SnapshotConfig),
        /// Inject and reply, without waiting for guest cooperation.
        PressPowerButton,
        BeginStopping(HostStopTrigger),
        /// An idempotent shutdown still contributes its trigger to ExitFacts.
        RecordStopTrigger(HostStopTrigger),
        /// Includes ErrorHeld: exit without applying error_hold again.
        Exit(HostStopTrigger),
        Done,
    }

    pub fn admit(phase: Phase, op: Op) -> Result<Action, Rejection> {
        use GuestPhase::{Busy, Paused, Running};
        use Phase::{Configuring, ErrorHeld, Importing, Owned, Stopping};

        match (phase, op) {
            (_, Op::ShutdownVmm) => {
                let trigger = HostStopTrigger::ShutdownVmm;
                Ok(match phase {
                    Owned(_) => Action::BeginStopping(trigger),
                    Stopping => Action::RecordStopTrigger(trigger),
                    Configuring | Importing | ErrorHeld => Action::Exit(trigger),
                })
            }
            (Owned(_), Op::PowerOffVm) => Ok(Action::BeginStopping(HostStopTrigger::PowerOffVm)),
            (_, Op::PowerOffVm) => Err(Rejection::RequiresOwned),
            (Configuring, Op::Configure(edit)) => Ok(Action::Edit(edit)),
            (Configuring, Op::SetLifecyclePolicy(policy)) => Ok(Action::SetLifecyclePolicy(policy)),
            (Configuring, Op::Build) => Ok(Action::Build),
            (Configuring, Op::Start) => Ok(Action::Start),
            (Configuring, Op::RestoreSnapshot(config)) => Ok(Action::Restore(config)),
            (Configuring, _) => Err(Rejection::NotOwned),
            (Importing, _) => Err(Rejection::Importing),
            (Owned(Busy(BusyKind::Pausing)), Op::Pause) => Ok(Action::JoinPause),
            (Owned(Busy(_)), _) => Err(Rejection::Busy),
            (Owned(_), Op::Configure(_) | Op::SetLifecyclePolicy(_) | Op::RestoreSnapshot(_)) => {
                Err(Rejection::ConfigFrozen)
            }
            (Owned(_), Op::Build) => Err(Rejection::AlreadyOwned),
            (Owned(_), Op::Start) => Err(Rejection::UseResume),
            (Owned(Running), Op::Pause) => Ok(Action::Pause),
            (Owned(Paused), Op::Pause) | (Owned(Running), Op::Resume) => Ok(Action::Done),
            (Owned(Paused), Op::Resume) => Ok(Action::Resume),
            (Owned(Paused), Op::SaveSnapshot(config)) => Ok(Action::Save(config)),
            (Owned(Running), Op::SaveSnapshot(_)) => Err(Rejection::RequiresPaused),
            (Owned(Running), Op::PressPowerButton) => Ok(Action::PressPowerButton),
            (Owned(Paused), Op::PressPowerButton) => Err(Rejection::RequiresRunning),
            (Stopping, _) => Err(Rejection::ShuttingDown),
            (ErrorHeld, _) => Err(Rejection::ErrorHeld),
        }
    }
}

/// A thread exit outside expected teardown is a fault, not a normal guest event.
pub fn stray_report(vcpu: VcpuId, report: VcpuReport) -> ExitFacts {
    match report {
        VcpuReport::Exited => FaultFact::Vcpu {
            vcpu,
            fault: VcpuFault::ThreadGone,
        }
        .into(),
        _ => ExitFacts::from_vcpu_report(vcpu, report),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids() -> BTreeSet<ResourceId> {
        [
            ResourceId::Vcpu(VcpuId(0)),
            ResourceId::Vcpu(VcpuId(1)),
            ResourceId::Device("disk0".into()),
            ResourceId::Pit,
            ResourceId::Task(7),
        ]
        .into()
    }

    #[test]
    fn exit_facts_merge_laws() {
        let facts = [
            ExitFacts::from(GuestExitEvent::Reset),
            ExitFacts::from(GuestExitEvent::PowerOff),
            ExitFacts::from(HostStopTrigger::ShutdownVmm),
            ExitFacts::from(GuestExitEvent::Crash),
            ExitFacts::from(FaultFact::Vcpu {
                vcpu: VcpuId(0),
                fault: VcpuFault::ThreadGone,
            }),
        ];
        for a in &facts {
            for b in &facts {
                assert_eq!(a.clone().merge(a.clone()), *a);
                assert_eq!(a.clone().merge(b.clone()), b.clone().merge(a.clone()));
                for c in &facts {
                    assert_eq!(
                        a.clone().merge(b.clone()).merge(c.clone()),
                        a.clone().merge(b.clone().merge(c.clone()))
                    );
                }
            }
        }
        let normal = facts[0]
            .clone()
            .merge(facts[1].clone())
            .merge(facts[2].clone());
        let policy = LifecyclePolicy {
            error_hold: true,
            ..LifecyclePolicy::default()
        };
        assert_eq!(derive_exit_code(&normal), 0);
        assert!(!should_error_hold(&normal, &policy));
        for abnormal in &facts[3..] {
            let merged = normal.clone().merge(abnormal.clone());
            assert_eq!(derive_exit_code(&merged), 1);
            assert!(should_error_hold(&merged, &policy));
            assert!(!should_error_hold(&merged, &LifecyclePolicy::default()));
        }
    }

    #[test]
    fn convergence_fold_is_commutative_and_idempotent() {
        let reports = [
            (
                ResourceId::Vcpu(VcpuId(0)),
                ResourceReport::Completed(ExitFacts::default()),
            ),
            (
                ResourceId::Vcpu(VcpuId(0)),
                ResourceReport::Observed(GuestExitEvent::PowerOff.into()),
            ),
            (
                ResourceId::Device("disk0".into()),
                ResourceReport::Completed(
                    FaultFact::Backend {
                        id: "disk0".into(),
                        message: "flush failed".into(),
                    }
                    .into(),
                ),
            ),
            (
                ResourceId::Vcpu(VcpuId(99)),
                ResourceReport::Observed(GuestExitEvent::Crash.into()),
            ),
        ];
        for (a_id, a) in &reports {
            for (b_id, b) in &reports {
                let tally = Convergence::new(ids(), ExitFacts::default());
                assert_eq!(
                    tally
                        .clone()
                        .record(a_id.clone(), a.clone())
                        .record(b_id.clone(), b.clone()),
                    tally
                        .clone()
                        .record(b_id.clone(), b.clone())
                        .record(a_id.clone(), a.clone())
                );
                assert_eq!(
                    tally.clone().record(a_id.clone(), a.clone()),
                    tally
                        .record(a_id.clone(), a.clone())
                        .record(a_id.clone(), a.clone())
                );
            }
        }
    }

    #[test]
    fn facts_after_completion_are_retained_but_unknown_is_absorbed() {
        let expected = ExitFacts::from(HostStopTrigger::PowerOffVm)
            .merge(HostStopTrigger::ShutdownVmm.into())
            .merge(GuestExitEvent::PowerOff.into())
            .merge(GuestExitEvent::Crash.into())
            .merge(
                FaultFact::Backend {
                    id: "disk0".into(),
                    message: "flush failed".into(),
                }
                .into(),
            );
        let tally = Convergence::new(ids(), HostStopTrigger::PowerOffVm.into())
            .record(
                ResourceId::Vcpu(VcpuId(0)),
                ResourceReport::Completed(GuestExitEvent::PowerOff.into()),
            )
            .record(
                ResourceId::Vcpu(VcpuId(0)),
                ResourceReport::Observed(GuestExitEvent::Crash.into()),
            )
            .record(
                ResourceId::Vcpu(VcpuId(99)),
                ResourceReport::Completed(FaultFact::PauseTimeout.into()),
            )
            .record(
                ResourceId::Device("disk0".into()),
                ResourceReport::Completed(
                    FaultFact::Backend {
                        id: "disk0".into(),
                        message: "flush failed".into(),
                    }
                    .into(),
                ),
            )
            .merge_facts(HostStopTrigger::ShutdownVmm.into());
        assert!(!tally.is_complete());
        assert_eq!(tally.members(), &ids());
        assert_eq!(tally.awaiting().len(), 3);
        let tally = tally
            .record(
                ResourceId::Vcpu(VcpuId(1)),
                ResourceReport::Completed(ExitFacts::default()),
            )
            .record(
                ResourceId::Pit,
                ResourceReport::Completed(ExitFacts::default()),
            )
            .record(
                ResourceId::Task(7),
                ResourceReport::Completed(ExitFacts::default()),
            );
        assert!(tally.is_complete());
        assert_eq!(tally.facts(), &expected);
        assert_eq!(tally.into_facts(), expected);
    }

    #[test]
    fn snapshot_and_retry_admission() {
        use rules::{Action, Rejection, admit};
        let config = SnapshotConfig {
            path: "/snapshot".into(),
        };
        let paused = Phase::Owned(GuestPhase::Paused);
        let running = Phase::Owned(GuestPhase::Running);
        assert_eq!(
            admit(paused, Op::SaveSnapshot(config.clone())),
            Ok(Action::Save(config.clone()))
        );
        assert_eq!(
            admit(running, Op::SaveSnapshot(config.clone())),
            Err(Rejection::RequiresPaused)
        );
        assert_eq!(
            admit(Phase::Configuring, Op::RestoreSnapshot(config.clone())),
            Ok(Action::Restore(config))
        );
        assert_eq!(admit(Phase::Configuring, Op::Build), Ok(Action::Build));
        assert_eq!(admit(Phase::Configuring, Op::Start), Ok(Action::Start));
        assert_eq!(admit(paused, Op::Start), Err(Rejection::UseResume));
        assert_eq!(admit(running, Op::Start), Err(Rejection::UseResume));
        assert_eq!(admit(paused, Op::Resume), Ok(Action::Resume));
        assert_eq!(admit(paused, Op::Pause), Ok(Action::Done));
        assert_eq!(
            admit(Phase::Owned(GuestPhase::Busy(BusyKind::Pausing)), Op::Pause),
            Ok(Action::JoinPause)
        );
        assert_eq!(
            admit(running, Op::PressPowerButton),
            Ok(Action::PressPowerButton)
        );
        assert_eq!(
            admit(paused, Op::PressPowerButton),
            Err(Rejection::RequiresRunning)
        );
        assert_eq!(
            admit(Phase::Configuring, Op::PowerOffVm),
            Err(Rejection::RequiresOwned)
        );
        assert_eq!(
            admit(Phase::Stopping, Op::ShutdownVmm),
            Ok(Action::RecordStopTrigger(HostStopTrigger::ShutdownVmm))
        );
        assert_eq!(
            admit(Phase::ErrorHeld, Op::ShutdownVmm),
            Ok(Action::Exit(HostStopTrigger::ShutdownVmm))
        );
        assert!(Convergence::new(BTreeSet::new(), ExitFacts::default()).is_complete());
    }
}

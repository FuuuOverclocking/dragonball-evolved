//! Pure lifecycle admission and report convergence. No channels or host effects.

use std::collections::BTreeSet;

use api::boot::BootConfig;
use api::disk::DiskConfig;
use api::lifecycle::SnapshotConfig;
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
    Built,
    Running,
    Pausing,
    Paused,
    Stopping,
    Stopped,
}

impl From<Phase> for api::instance_info::VmState {
    fn from(phase: Phase) -> Self {
        match phase {
            Phase::Configuring => Self::Configuring,
            Phase::Built => Self::Built,
            Phase::Running => Self::Running,
            Phase::Pausing => Self::Pausing,
            Phase::Paused => Self::Paused,
            Phase::Stopping => Self::Stopping,
            Phase::Stopped => Self::Stopped,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Op {
    Configure(ConfigEdit),
    Build,
    Start,
    Pause,
    Resume,
    SaveSnapshot(SnapshotConfig),
    RestoreSnapshot(SnapshotConfig),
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
    Stop(StopReason),
    Exited,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Input {
    Op(RequestId, Op),
    Vcpu(VcpuId, VcpuReport),
}

/// Declaration order is diagnostic priority. Join is max: associative,
/// commutative, and idempotent. A Stop cannot disappear behind a Parked report.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum StopReason {
    GuestReset,
    GuestPowerOff,
    HostRequest,
    GuestCrash,
    VcpuFault { vcpu: VcpuId, fault: VcpuFault },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum VcpuFault {
    FailEntry(u64),
    InternalError(u32),
    RunErrno(i32),
    UnhandledExit(u32),
    ThreadGone,
}

impl StopReason {
    pub fn join(self, other: Self) -> Self {
        self.max(other)
    }
}

/// Membership is retained separately from awaiting: a known vCPU can report a
/// legitimate Stop *after* Parked or Exited. Unknown identities are ignored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PauseTally {
    members: BTreeSet<VcpuId>,
    awaiting: BTreeSet<VcpuId>,
    stop: Option<StopReason>,
}

pub enum PauseVerdict {
    Pending(PauseTally),
    Parked(AllParked),
    Stop(StopReason),
}

impl PauseTally {
    pub fn new(vcpus: BTreeSet<VcpuId>) -> Self {
        Self {
            members: vcpus.clone(),
            awaiting: vcpus,
            stop: None,
        }
    }

    pub fn record(mut self, vcpu: VcpuId, report: VcpuReport) -> Self {
        if !self.members.contains(&vcpu) {
            return self;
        }
        match report {
            VcpuReport::Parked => {
                self.awaiting.remove(&vcpu);
            }
            VcpuReport::Stop(reason) => {
                self.stop = Some(self.stop.map_or(reason, |r| r.join(reason)))
            }
            VcpuReport::Exited => {
                let reason = StopReason::VcpuFault {
                    vcpu,
                    fault: VcpuFault::ThreadGone,
                };
                self.stop = Some(self.stop.map_or(reason, |r| r.join(reason)));
            }
        }
        self
    }

    pub fn verdict(self) -> PauseVerdict {
        if let Some(reason) = self.stop {
            PauseVerdict::Stop(reason)
        } else if self.awaiting.is_empty() {
            PauseVerdict::Parked(AllParked(()))
        } else {
            PauseVerdict::Pending(self)
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExitTally {
    members: BTreeSet<VcpuId>,
    awaiting: BTreeSet<VcpuId>,
    reason: StopReason,
}

pub enum ExitVerdict {
    Pending(ExitTally),
    Exited(AllExited, StopReason),
}

impl ExitTally {
    pub fn new(vcpus: BTreeSet<VcpuId>, reason: StopReason) -> Self {
        Self {
            members: vcpus.clone(),
            awaiting: vcpus,
            reason,
        }
    }

    pub fn record(mut self, vcpu: VcpuId, report: VcpuReport) -> Self {
        if !self.members.contains(&vcpu) {
            return self;
        }
        match report {
            VcpuReport::Exited => {
                self.awaiting.remove(&vcpu);
            }
            VcpuReport::Stop(reason) => self.reason = self.reason.join(reason),
            VcpuReport::Parked => {}
        }
        self
    }

    pub fn verdict(self) -> ExitVerdict {
        if self.awaiting.is_empty() {
            ExitVerdict::Exited(AllExited(()), self.reason)
        } else {
            ExitVerdict::Pending(self)
        }
    }
}

pub struct AllParked(());
pub struct AllExited(());

pub mod rules {
    use api::lifecycle::SnapshotConfig;

    use super::{ConfigEdit, Op};

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Rejection {
        NotBuilt,
        AlreadyStarted,
        ConfigFrozen,
        Busy,
        UseResume,
        ShuttingDown,
        RequiresPaused,
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum FromConfiguring {
        Edit(ConfigEdit),
        Build { then_start: bool },
        Restore(SnapshotConfig),
        Exit,
        Reject(Rejection),
    }
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum FromBuilt {
        Start,
        Done,
        Stop,
        Reject(Rejection),
    }
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum FromRunning {
        Pause,
        Done,
        Stop,
        Reject(Rejection),
    }
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum FromPausing {
        Join,
        Stop,
        Reject(Rejection),
    }
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum FromPaused {
        Resume,
        Save(SnapshotConfig),
        Done,
        Stop,
        Reject(Rejection),
    }
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum FromStopping {
        Done,
        Reject(Rejection),
    }

    pub fn configuring(op: Op) -> FromConfiguring {
        use FromConfiguring::*;
        match op {
            Op::Configure(edit) => Edit(edit),
            Op::Build => Build { then_start: false },
            Op::Start => Build { then_start: true },
            Op::RestoreSnapshot(config) => Restore(config),
            Op::ShutdownVmm => Exit,
            _ => Reject(Rejection::NotBuilt),
        }
    }
    pub fn built(op: &Op) -> FromBuilt {
        use FromBuilt::*;
        match op {
            Op::Start => Start,
            Op::Build => Done,
            Op::ShutdownVmm => Stop,
            Op::Configure(_) | Op::RestoreSnapshot(_) => Reject(Rejection::ConfigFrozen),
            Op::SaveSnapshot(_) => Reject(Rejection::RequiresPaused),
            _ => Reject(Rejection::NotBuilt),
        }
    }
    pub fn running(op: &Op) -> FromRunning {
        use FromRunning::*;
        match op {
            Op::Pause => Pause,
            Op::Start | Op::Resume => Done,
            Op::ShutdownVmm => Stop,
            Op::Configure(_) | Op::RestoreSnapshot(_) => Reject(Rejection::ConfigFrozen),
            Op::Build => Reject(Rejection::AlreadyStarted),
            Op::SaveSnapshot(_) => Reject(Rejection::RequiresPaused),
        }
    }
    pub fn pausing(op: &Op) -> FromPausing {
        match op {
            Op::Pause => FromPausing::Join,
            Op::ShutdownVmm => FromPausing::Stop,
            _ => FromPausing::Reject(Rejection::Busy),
        }
    }
    pub fn paused(op: &Op) -> FromPaused {
        use FromPaused::*;
        match op {
            Op::Resume => Resume,
            Op::Pause => Done,
            Op::ShutdownVmm => Stop,
            Op::SaveSnapshot(config) => Save(config.clone()),
            Op::Start => Reject(Rejection::UseResume),
            Op::Build => Reject(Rejection::AlreadyStarted),
            Op::Configure(_) | Op::RestoreSnapshot(_) => Reject(Rejection::ConfigFrozen),
        }
    }
    pub fn stopping(op: &Op) -> FromStopping {
        match op {
            Op::ShutdownVmm => FromStopping::Done,
            _ => FromStopping::Reject(Rejection::ShuttingDown),
        }
    }
}

pub fn stray_report(vcpu: VcpuId, report: VcpuReport) -> Option<StopReason> {
    match report {
        VcpuReport::Parked => None,
        VcpuReport::Stop(reason) => Some(reason),
        VcpuReport::Exited => Some(StopReason::VcpuFault {
            vcpu,
            fault: VcpuFault::ThreadGone,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids() -> BTreeSet<VcpuId> {
        [VcpuId(0), VcpuId(1)].into()
    }

    #[test]
    fn stop_join_laws() {
        let reasons = [
            StopReason::GuestReset,
            StopReason::GuestPowerOff,
            StopReason::HostRequest,
            StopReason::GuestCrash,
            StopReason::VcpuFault {
                vcpu: VcpuId(0),
                fault: VcpuFault::ThreadGone,
            },
        ];
        for a in reasons {
            for b in reasons {
                assert_eq!(a.join(a), a);
                assert_eq!(a.join(b), b.join(a));
                for c in reasons {
                    assert_eq!(a.join(b).join(c), a.join(b.join(c)));
                }
            }
        }
    }

    #[test]
    fn pause_fold_is_commutative_and_idempotent() {
        let reports = [
            (VcpuId(0), VcpuReport::Parked),
            (VcpuId(0), VcpuReport::Stop(StopReason::GuestPowerOff)),
            (VcpuId(1), VcpuReport::Exited),
            (VcpuId(99), VcpuReport::Stop(StopReason::GuestCrash)),
        ];
        for a in reports {
            for b in reports {
                let tally = PauseTally::new(ids());
                assert_eq!(
                    tally.clone().record(a.0, a.1).record(b.0, b.1),
                    tally.clone().record(b.0, b.1).record(a.0, a.1)
                );
                assert_eq!(
                    tally.clone().record(a.0, a.1),
                    tally.record(a.0, a.1).record(a.0, a.1)
                );
            }
        }
    }

    #[test]
    fn stop_after_parked_or_exited_is_retained_but_unknown_is_absorbed() {
        let tally = PauseTally::new(ids())
            .record(VcpuId(0), VcpuReport::Parked)
            .record(VcpuId(0), VcpuReport::Stop(StopReason::GuestPowerOff));
        assert!(matches!(
            tally.verdict(),
            PauseVerdict::Stop(StopReason::GuestPowerOff)
        ));
        let tally = ExitTally::new(ids(), StopReason::HostRequest)
            .record(VcpuId(0), VcpuReport::Exited)
            .record(VcpuId(0), VcpuReport::Stop(StopReason::GuestCrash))
            .record(
                VcpuId(99),
                VcpuReport::Stop(StopReason::VcpuFault {
                    vcpu: VcpuId(99),
                    fault: VcpuFault::ThreadGone,
                }),
            )
            .record(VcpuId(1), VcpuReport::Exited);
        assert!(matches!(
            tally.verdict(),
            ExitVerdict::Exited(_, StopReason::GuestCrash)
        ));
    }

    #[test]
    fn exit_fold_laws() {
        let events = [
            VcpuReport::Parked,
            VcpuReport::Exited,
            VcpuReport::Stop(StopReason::GuestCrash),
        ];
        for a in events {
            for b in events {
                let tally = ExitTally::new(ids(), StopReason::GuestReset);
                assert_eq!(
                    tally.clone().record(VcpuId(0), a).record(VcpuId(0), b),
                    tally.clone().record(VcpuId(0), b).record(VcpuId(0), a)
                );
                assert_eq!(
                    tally.clone().record(VcpuId(0), a),
                    tally.record(VcpuId(0), a).record(VcpuId(0), a)
                );
            }
        }
    }

    #[test]
    fn snapshot_and_retry_admission() {
        use rules::*;
        let config = SnapshotConfig {
            path: "/snapshot".into(),
        };
        let save = Op::SaveSnapshot(config.clone());
        assert!(matches!(paused(&save), FromPaused::Save(_)));
        assert!(matches!(
            running(&save),
            FromRunning::Reject(Rejection::RequiresPaused)
        ));
        assert!(matches!(
            configuring(Op::RestoreSnapshot(config)),
            FromConfiguring::Restore(_)
        ));
        assert_eq!(paused(&Op::Start), FromPaused::Reject(Rejection::UseResume));
        assert_eq!(pausing(&Op::Pause), FromPausing::Join);
        assert_eq!(running(&Op::Start), FromRunning::Done);
        assert_eq!(stopping(&Op::ShutdownVmm), FromStopping::Done);
        assert!(matches!(
            PauseTally::new(BTreeSet::new()).verdict(),
            PauseVerdict::Parked(_)
        ));
        assert!(matches!(
            ExitTally::new(BTreeSet::new(), StopReason::HostRequest).verdict(),
            ExitVerdict::Exited(_, _)
        ));
    }
}

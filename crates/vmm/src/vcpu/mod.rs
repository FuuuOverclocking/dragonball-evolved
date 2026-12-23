mod run_target;
mod thread;

use primitive::{Gpa, PioPort, VcpuId};

pub(crate) use self::run_target::{ParkEpoch, RunTarget, RunTargetWriter, run_target_slot};
pub(crate) use self::thread::spawn_vcpu;
use crate::duration_tally::DurationTally;
use crate::kvm::{StateError, VcpuKicker, VcpuState};
use crate::lifecycle::StopCause;

/// Unread reports the `vmm-main` channel has room for per vCPU: `Started`, `Parked`, one of
/// (`SlowExit` | `Stop` | `Captured`) and `Exited`.
///
/// Only a vCPU told to park again and again before `vmm-main` reads its reports can have more. It
/// then waits for room outside the guest, which cannot deadlock: `vmm-main` never waits for a vCPU
/// to make progress.
pub(crate) const REPORTS_PER_VCPU: usize = 4;

/// Slow-path guest I/O access forwarded from a vCPU thread to `vmm-main`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SlowAccess {
    PioRead { port: PioPort, len: usize },
    PioWrite { port: PioPort, data: Vec<u8> },
    MmioRead { addr: Gpa, len: usize },
    MmioWrite { addr: Gpa, data: Vec<u8> },
}

/// Slow-path exit forwarded to `vmm-main` together with its single-use reply channel.
///
/// The reply carries the read bytes for `PioRead`/`MmioRead` and an empty vector for writes.
#[derive(Debug)]
pub(crate) struct SlowExit {
    pub vcpu: VcpuId,
    pub access: SlowAccess,
    pub reply: oneshot::Sender<Vec<u8>>,
}

/// Answer owed to a vCPU waiting on a [`SlowExit`], with the bytes to return already decided.
#[derive(Debug)]
pub(crate) struct SlowReply {
    reply: oneshot::Sender<Vec<u8>>,
    data: Vec<u8>,
}

impl SlowReply {
    pub(crate) fn new(reply: oneshot::Sender<Vec<u8>>, data: Vec<u8>) -> Self {
        Self { reply, data }
    }

    /// Wakes the vCPU with the bytes; a vCPU that is already gone is ignored.
    pub(crate) fn send(self) {
        let _ = self.reply.send(self.data);
    }
}

/// Event reported from a vCPU thread to `vmm-main`.
pub(crate) enum VcpuReport {
    Started {
        vcpu: VcpuId,
        kicker: VcpuKicker,
    },
    SlowExit(SlowExit),
    /// The vCPU completed its last instruction, slow-path accesses included, and stays out of the
    /// guest until its target is no longer `RunTarget::Park(epoch)`.
    Parked {
        vcpu: VcpuId,
        epoch: ParkEpoch,
    },
    /// The state of the vCPU, which has parked and was asked for it.
    Captured {
        vcpu: VcpuId,
        state: Box<Result<VcpuState, StateError>>,
    },
    Stop {
        vcpu: VcpuId,
        cause: StopCause,
    },
    Exited {
        vcpu: VcpuId,
        panicked: bool,
        /// How long the vCPU waited for the answers to its slow exits.
        slow_exit_waits: DurationTally,
    },
}

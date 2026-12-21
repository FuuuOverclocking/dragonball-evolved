mod run_target;
mod thread;

use primitive::{Gpa, PioPort, VcpuId};

pub(crate) use self::run_target::{RunTargetWriter, run_target_slot};
pub(crate) use self::thread::spawn_vcpu;
use crate::kvm::VcpuKicker;
use crate::lifecycle::StopCause;

/// Maximum number of unread reports a single vCPU thread can ever have in flight simultaneously:
/// `Started` + at most one of (`SlowExit` | `Stop`) + `Exited`.
///
/// Sizing the `vmm-main` report channel to `REPORTS_PER_VCPU * vcpu_count` guarantees that
/// `blocking_send` on vCPU threads never waits on backpressure.
pub(crate) const REPORTS_PER_VCPU: usize = 3;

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
    Started { vcpu: VcpuId, kicker: VcpuKicker },
    SlowExit(SlowExit),
    Stop { vcpu: VcpuId, cause: StopCause },
    Exited { vcpu: VcpuId, panicked: bool },
}

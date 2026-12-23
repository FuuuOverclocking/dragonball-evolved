//! The states of a VMM whose machine has some number of vCPUs, for tests here and in the shell.

use std::time::Instant;

use primitive::VcpuId;

use crate::lifecycle::facts::{Executor, ExitFacts, GuestExitEvent, StopCause};
use crate::lifecycle::importing::Importing;
use crate::lifecycle::running::Spawned;
use crate::lifecycle::step::{Next, Step};
use crate::lifecycle::vmm::Vmm;
use crate::vcpu::ParkEpoch;

pub(crate) const RESET: StopCause = StopCause::Guest(GuestExitEvent::Reset);

pub(crate) fn vcpu(id: u32) -> Executor {
    Executor::Vcpu(VcpuId::new(id))
}

pub(crate) fn spawned(vcpus: u32) -> Spawned {
    Spawned {
        executors: (0..vcpus).map(vcpu).collect(),
        faults: ExitFacts::default(),
    }
}

fn next(step: Step) -> Vmm {
    match step.next {
        Next::Continue(vmm) => vmm,
        Next::Launch(_) | Next::Exit(_) => panic!("the VMM does not go on"),
    }
}

pub(crate) fn running(vcpus: u32) -> Vmm {
    let live = spawned(vcpus).into_live().expect("there are no faults");
    next(live.run())
}

/// In the first round of parking, of which no vCPU has reported yet.
pub(crate) fn pausing(vcpus: u32) -> Vmm {
    let Vmm::Running(state) = running(vcpus) else {
        unreachable!("the machine started without faults");
    };
    next(state.pause())
}

pub(crate) fn paused(vcpus: u32) -> Vmm {
    let epoch = ParkEpoch::default().next();
    (0..vcpus).fold(pausing(vcpus), |vmm, id| {
        let Vmm::Pausing(state) = vmm else {
            unreachable!("a vCPU has not parked yet");
        };
        next(state.parked(vcpu(id), epoch))
    })
}

/// Being saved, but no vCPU has reported its state yet.
pub(crate) fn saving(vcpus: u32) -> Vmm {
    let Vmm::Paused(state) = paused(vcpus) else {
        unreachable!("every vCPU has parked");
    };
    next(state.save())
}

pub(crate) fn importing(resume: bool) -> Vmm {
    Vmm::Importing(Importing { resume })
}

/// Stopping since `now`, because the guest asked for a reset.
pub(crate) fn stopping(vcpus: u32, now: Instant) -> Vmm {
    let Vmm::Running(state) = running(vcpus) else {
        unreachable!("the machine started without faults");
    };
    next(state.into_live().stop(now, ExitFacts::from(RESET)))
}

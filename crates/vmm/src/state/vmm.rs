//! Nested `Vmm` / `Guest` typestates and `AllExited`-gated `HostMemory` ownership.

use std::collections::BTreeMap;
use std::mem;
use std::time::Duration;

use logger::{info_unlimited, warn_unlimited};
use memory::HostMemory;
use primitive::VcpuId;
use tokio::sync::mpsc as tokio_mpsc;
use tokio::time::Instant;

use crate::decision::exit_facts::ExitFacts;
use crate::decision::lifecycle::{BusyKind, GuestSummary, StateSummary};
use crate::decision::spec::VmSpecDraft;
use crate::kvm::{FrozenKvmState, FrozenVcpuState, FrozenVmState, KvmError};
use crate::machine::{AssembledVm, Machine};
use crate::state::proofs::{AllExited, AllParked};
use crate::vcpu::{VcpuCmd, VcpuHandle, VcpuMsg};
use crate::vmm_server::ApiReplyGuard;

/// Wrapper enforcing that `HostMemory` (`munmap`) is only dropped with an [`AllExited`] proof,
/// or explicitly leaked via [`Self::leak_on_timeout`] when `StoppingTimeout` expires.
pub(crate) struct OwnedHostMemory {
    inner: Option<HostMemory>,
}

impl OwnedHostMemory {
    pub(crate) fn new(host: HostMemory) -> Self {
        Self { inner: Some(host) }
    }

    #[cfg(test)]
    pub(crate) fn reservation_base(&self) -> std::ptr::NonNull<u8> {
        self.inner
            .as_ref()
            .expect("OwnedHostMemory is still live")
            .reservation_base()
    }

    /// Releases `HostMemory` (executing `munmap`) once [`AllExited`] proves no thread holds HVAs.
    pub(crate) fn release(mut self, _proof: AllExited) {
        drop(self.inner.take());
    }

    /// Intentionally skips `munmap` when a wedged thread prevents minting [`AllExited`], leaving
    /// address-space reclamation to the kernel on process exit.
    pub(crate) fn leak_on_timeout(mut self) {
        if let Some(host) = self.inner.take() {
            mem::forget(host);
        }
    }
}

impl Drop for OwnedHostMemory {
    fn drop(&mut self) {
        debug_assert!(
            self.inner.is_none(),
            "OwnedHostMemory dropped without AllExited proof or leak_on_timeout"
        );
        if let Some(host) = self.inner.take() {
            // Never unmap without an `AllExited` proof even in release builds.
            mem::forget(host);
        }
    }
}

/// Top-level VMM process-ownership state (`docs/lifecycle.md` §2.1).
pub(crate) enum Vmm {
    Configuring(VmSpecDraft),
    #[allow(
        dead_code,
        reason = "reserved for incoming migration/handover per docs/lifecycle.md"
    )]
    Importing,
    Owned(Box<OwnedVmm>),
    Stopping(Box<StoppingVmm>),
    ErrorHeld(Box<ErrorHeldVmm>),
}

impl Vmm {
    pub(crate) fn summary(&self) -> StateSummary {
        match self {
            Self::Configuring(_) => StateSummary::Configuring,
            Self::Importing => StateSummary::Importing,
            Self::Owned(owned) => StateSummary::Owned {
                guest: owned.guest.summary(),
                has_ever_run: owned.has_ever_run,
                pending_retires: owned.pending_retires,
            },
            Self::Stopping(_) => StateSummary::Stopping,
            Self::ErrorHeld(_) => StateSummary::ErrorHeld,
        }
    }
}

/// Exclusively owned VM resources inside `Vmm::Owned`.
pub(crate) struct OwnedVmm {
    pub(crate) machine: Machine,
    pub(crate) host_memory: OwnedHostMemory,
    pub(crate) vcpus: BTreeMap<VcpuId, VcpuHandle>,
    pub(crate) vcpu_msg_rx: tokio_mpsc::Receiver<VcpuMsg>,
    pub(crate) guest: Guest,
    pub(crate) has_ever_run: bool,
    pub(crate) pending_retires: usize,
    pub(crate) error_hold: bool,
    pub(crate) stopping_timeout: Option<Duration>,
}

impl OwnedVmm {
    /// Constructs a new `OwnedVmm` in `Guest::Paused` directly from [`AssembledVm`].
    pub(crate) fn from_assembled(
        assembled: AssembledVm,
        error_hold: bool,
        stopping_timeout: Option<Duration>,
    ) -> Self {
        Self {
            machine: assembled.machine,
            host_memory: OwnedHostMemory::new(assembled.host_memory),
            vcpus: assembled.vcpus,
            vcpu_msg_rx: assembled.vcpu_msg_rx,
            guest: Guest::Paused(Box::new(PausedGuest {
                _all_parked: AllParked::mint(),
                frozen: assembled.initial_frozen,
            })),
            has_ever_run: false,
            pending_retires: 0,
            error_hold,
            stopping_timeout,
        }
    }

    /// Transitions `Guest::Paused -> Guest::Running`, restoring VM timers and waking all vCPUs.
    pub(crate) fn resume_from_paused(&mut self) -> Result<(), KvmError> {
        let Guest::Paused(paused) = &self.guest else {
            unreachable!("resume_from_paused called outside Guest::Paused");
        };

        paused
            .frozen
            .vm
            .restore_for_resume(&self.machine.vm, self.has_ever_run)?;
        let notify_kvmclock_stop = self.has_ever_run;

        self.machine.chardev.set_rx_enabled(true);
        for vcpu in self.vcpus.values() {
            vcpu.send_cmd_and_kick(VcpuCmd::Resume {
                notify_kvmclock_stop,
            });
        }

        if self.has_ever_run {
            info_unlimited!("Resuming guest execution ({} vCPUs)", self.vcpus.len());
        } else {
            info_unlimited!("Starting guest execution ({} vCPUs)", self.vcpus.len());
        }

        self.has_ever_run = true;
        self.guest = Guest::Running(RunningGuest { _private: () });
        Ok(())
    }

    /// Synchronously stops and joins all still-parked vCPUs and releases `HostMemory` cleanly
    /// if first-boot `resume_from_paused` fails during `Configuring -> Start`.
    pub(crate) fn rollback_parked(self, stdio_claim: &mut Option<crate::chardev::StdioClaim>) {
        let Self {
            machine,
            host_memory,
            vcpus,
            vcpu_msg_rx,
            guest,
            ..
        } = self;
        drop(guest);
        for (_, handle) in vcpus {
            handle.stop_parked_for_rollback();
        }
        drop(vcpu_msg_rx);
        let Machine {
            vm,
            memory_map,
            legacy,
            chardev,
            ..
        } = machine;
        if let Some(claim) = chardev.into_reclaimed_stdio_claim() {
            *stdio_claim = Some(claim);
        }
        drop(legacy);
        drop(memory_map);
        let all_exited = AllExited::mint();
        drop(vm);
        host_memory.release(all_exited);
    }

    /// Transitions `Guest::Running -> Guest::Busy(Pausing)`, pausing chardev RX and kicking all
    /// live vCPUs into Stage 1 (`complete_userspace_io` + `-EINTR`) convergence.
    #[allow(
        dead_code,
        reason = "exercised in lifecycle tests until Pause/Resume API routes are exposed"
    )]
    pub(crate) fn begin_pause(&mut self, reply: Option<ApiReplyGuard<()>>) {
        info_unlimited!("Pausing guest execution ({} vCPUs)", self.vcpus.len());
        self.machine.chardev.set_rx_enabled(false);
        for vcpu in self.vcpus.values() {
            vcpu.send_cmd_and_kick(VcpuCmd::ParkAndFreeze);
        }
        self.guest = Guest::Busy(BusyGuest {
            parked_vcpus: BTreeMap::new(),
            pending_reply: reply,
        });
    }

    /// Completes Stage 2 of `Busy(Pausing) -> Paused` once every vCPU has reported `Parked` and
    /// `pending_retires == 0`.
    pub(crate) fn complete_pause(&mut self) -> Result<Option<ApiReplyGuard<()>>, KvmError> {
        let frozen_vm = FrozenVmState::capture_and_quiesce_pit(&self.machine.vm)?;
        let Guest::Busy(mut busy) = mem::replace(
            &mut self.guest,
            Guest::Running(RunningGuest { _private: () }),
        ) else {
            unreachable!("complete_pause called outside Guest::Busy");
        };

        let frozen = FrozenKvmState {
            vm: frozen_vm,
            vcpus: mem::take(&mut busy.parked_vcpus),
        };
        self.guest = Guest::Paused(Box::new(PausedGuest {
            _all_parked: AllParked::mint(),
            frozen,
        }));
        info_unlimited!("Guest paused cleanly");
        Ok(busy.pending_reply.take())
    }

    /// Consumes `OwnedVmm` and enters irreversible `Vmm::Stopping`, replying to any interrupted
    /// `Busy` caller via `ApiReplyGuard`'s drop fallback and kicking all remaining vCPUs to exit.
    pub(crate) fn into_stopping(
        self,
        initial_facts: ExitFacts,
        shutdown_replies: Vec<ApiReplyGuard<()>>,
    ) -> StoppingVmm {
        // Dropping `self.guest` automatically answers any pending `Busy` `ApiReplyGuard` with
        // `InterruptedByShutdown`.
        drop(self.guest);

        self.machine.chardev.request_stop();
        for vcpu in self.vcpus.values() {
            vcpu.send_cmd_and_kick(VcpuCmd::Exit);
        }

        let deadline = self.stopping_timeout.map(|d| Instant::now() + d);

        StoppingVmm {
            machine: self.machine,
            host_memory: self.host_memory,
            vcpus: self.vcpus,
            vcpu_msg_rx: self.vcpu_msg_rx,
            facts: initial_facts,
            shutdown_replies,
            deadline,
            stopping_timeout: self.stopping_timeout,
        }
    }

    /// Freezes execution and retains `HostMemory` and `KvmVm` live in `Vmm::ErrorHeld`.
    pub(crate) fn into_error_held(self, facts: ExitFacts) -> ErrorHeldVmm {
        drop(self.guest);
        self.machine.chardev.set_rx_enabled(false);
        for vcpu in self.vcpus.values() {
            vcpu.send_cmd_and_kick(VcpuCmd::ParkAndFreeze);
        }
        ErrorHeldVmm {
            machine: self.machine,
            host_memory: self.host_memory,
            vcpus: self.vcpus,
            vcpu_msg_rx: self.vcpu_msg_rx,
            facts,
            stopping_timeout: self.stopping_timeout,
        }
    }
}

/// Inner execution state inside `Vmm::Owned` (`docs/lifecycle.md` §2.2).
pub(crate) enum Guest {
    Paused(Box<PausedGuest>),
    Running(RunningGuest),
    #[allow(
        dead_code,
        reason = "exercised in lifecycle tests until Pause/Resume API routes are exposed"
    )]
    Busy(BusyGuest),
}

impl Guest {
    pub(crate) fn summary(&self) -> GuestSummary {
        match self {
            Self::Paused(_) => GuestSummary::Paused,
            Self::Running(_) => GuestSummary::Running,
            Self::Busy(_) => GuestSummary::Busy(BusyKind::Pausing),
        }
    }
}

/// Quiesced guest holding the unforgeable [`AllParked`] proof and immutable [`FrozenKvmState`].
pub(crate) struct PausedGuest {
    pub(crate) _all_parked: AllParked,
    pub(crate) frozen: FrozenKvmState,
}

/// Active running guest state.
pub(crate) struct RunningGuest {
    _private: (),
}

/// Machine-wide `Pausing` transition state accumulating per-vCPU frozen snapshots.
pub(crate) struct BusyGuest {
    pub(crate) parked_vcpus: BTreeMap<VcpuId, FrozenVcpuState>,
    pub(crate) pending_reply: Option<ApiReplyGuard<()>>,
}

/// Irreversible teardown state draining vCPU threads before releasing `KvmVm` and `HostMemory`.
pub(crate) struct StoppingVmm {
    pub(crate) machine: Machine,
    pub(crate) host_memory: OwnedHostMemory,
    pub(crate) vcpus: BTreeMap<VcpuId, VcpuHandle>,
    pub(crate) vcpu_msg_rx: tokio_mpsc::Receiver<VcpuMsg>,
    pub(crate) facts: ExitFacts,
    pub(crate) shutdown_replies: Vec<ApiReplyGuard<()>>,
    pub(crate) deadline: Option<Instant>,
    pub(crate) stopping_timeout: Option<Duration>,
}

impl StoppingVmm {
    pub(crate) fn all_vcpus_exited(&self) -> bool {
        self.vcpus.values().all(VcpuHandle::is_exited)
    }

    /// Completes clean teardown once all vCPU threads have exited: stops chardev helper, mints
    /// [`AllExited`], drops `KvmVm` (`close(vm_fd)` bulk EPT teardown), and finally releases
    /// `HostMemory` (`munmap`).
    pub(crate) async fn finish_clean(self) -> (ExitFacts, Vec<ApiReplyGuard<()>>) {
        debug_assert!(self.all_vcpus_exited());
        let Self {
            machine,
            host_memory,
            vcpus,
            vcpu_msg_rx,
            facts,
            shutdown_replies,
            stopping_timeout,
            ..
        } = self;

        drop(vcpus);
        drop(vcpu_msg_rx);

        let Machine {
            vm,
            memory_map,
            legacy,
            chardev,
            ..
        } = machine;

        let _ = chardev.shutdown_cleanly(stopping_timeout).await;
        drop(legacy);
        drop(memory_map);

        let all_exited = AllExited::mint();
        // Close `VmFd` BEFORE unmapping `HostMemory` so KVM destroys EPT pages in one bulk pass.
        drop(vm);
        host_memory.release(all_exited);

        (facts, shutdown_replies)
    }

    /// Completes teardown after `StoppingTimeout`: detaches remaining threads without blocking,
    /// intentionally leaks both `KvmVm` and `HostMemory` so wedged threads never dereference
    /// unmapped HVAs, and returns accumulated [`ExitFacts`].
    pub(crate) fn finish_timeout(self) -> (ExitFacts, Vec<ApiReplyGuard<()>>) {
        let Self {
            machine,
            host_memory,
            vcpus,
            vcpu_msg_rx,
            facts,
            shutdown_replies,
            ..
        } = self;

        // Dropping `VcpuHandle` detaches any wedged threads without blocking.
        drop(vcpus);
        drop(vcpu_msg_rx);

        let Machine {
            vm,
            memory_map,
            legacy,
            chardev,
            ..
        } = machine;

        chardev.request_stop();
        drop(chardev);
        drop(legacy);
        drop(memory_map);

        warn_unlimited!(
            "Stopping timeout expired; leaking KvmVm and HostMemory to protect wedged threads"
        );
        // Skip `KvmVm` close and `HostMemory` `munmap`; process exit reclaims both atomically.
        mem::forget(vm);
        host_memory.leak_on_timeout();

        (facts, shutdown_replies)
    }
}

/// Fault-frozen scene retained for inspection until `ShutdownVmm`.
pub(crate) struct ErrorHeldVmm {
    pub(crate) machine: Machine,
    pub(crate) host_memory: OwnedHostMemory,
    pub(crate) vcpus: BTreeMap<VcpuId, VcpuHandle>,
    pub(crate) vcpu_msg_rx: tokio_mpsc::Receiver<VcpuMsg>,
    pub(crate) facts: ExitFacts,
    pub(crate) stopping_timeout: Option<Duration>,
}

impl ErrorHeldVmm {
    /// Releases `ErrorHeld` into `StoppingVmm` when `ShutdownVmm` arrives.
    pub(crate) fn into_stopping(
        mut self,
        extra_facts: ExitFacts,
        shutdown_replies: Vec<ApiReplyGuard<()>>,
    ) -> StoppingVmm {
        self.facts.merge(extra_facts);
        self.machine.chardev.request_stop();
        for vcpu in self.vcpus.values() {
            vcpu.send_cmd_and_kick(VcpuCmd::Exit);
        }
        let deadline = self.stopping_timeout.map(|d| Instant::now() + d);

        StoppingVmm {
            machine: self.machine,
            host_memory: self.host_memory,
            vcpus: self.vcpus,
            vcpu_msg_rx: self.vcpu_msg_rx,
            facts: self.facts,
            shutdown_replies,
            deadline,
            stopping_timeout: self.stopping_timeout,
        }
    }
}

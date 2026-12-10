//! Dedicated vCPU thread lifecycle, zero-allocation slow-path forwarding, and two-stage quiesce.
//!
//! Each vCPU thread owns its [`BoundVcpu`] (`!Send`) and starts parked so `Build` lands directly
//! in `Guest::Paused` with an initial [`FrozenVcpuState`]. While `Running`, any PIO/MMIO exit is
//! forwarded to `vmm-main` over a bounded channel; when `SlowExitReply::Continue` arrives, the
//! vCPU loops straight back into `KVM_RUN` without draining `cmd_rx`, allowing KVM to finish
//! `complete_userspace_io` (including multi-fragment MMIO) before `immediate_exit = 1` produces
//! `VcpuExit::Interrupted` (`-EINTR`, `linux/arch/x86/kvm/x86.c:9052-9066`).

use std::io;
use std::sync::mpsc as std_mpsc;
use std::thread::{self, JoinHandle};

use kvm_bindings::{KVM_SYSTEM_EVENT_CRASH, KVM_SYSTEM_EVENT_RESET, KVM_SYSTEM_EVENT_SHUTDOWN};
use primitive::{Gpa, PioPort, VcpuId};
use tokio::sync::mpsc as tokio_mpsc;

use crate::decision::exit_facts::GuestExitEvent;
use crate::kvm::{
    BoundVcpu, FrozenVcpuState, KickError, KickSignal, KvmError, KvmVcpu, VcpuExit, VcpuKicker,
};

/// Control command sent from `vmm-main` to a vCPU thread.
#[derive(Debug, Clone, Copy)]
pub(crate) enum VcpuCmd {
    Resume { notify_kvmclock_stop: bool },
    ParkAndFreeze,
    Exit,
}

/// Inline PIO/MMIO slow-path exit payload (at most 8 bytes per x86 exit, zero heap allocation).
#[derive(Debug, Clone, Copy)]
pub(crate) enum SlowExitKind {
    IoIn {
        port: PioPort,
        len: u8,
    },
    IoOut {
        port: PioPort,
        data: [u8; 8],
        len: u8,
    },
    MmioRead {
        addr: Gpa,
        len: u8,
    },
    MmioWrite {
        addr: Gpa,
        data: [u8; 8],
        len: u8,
    },
}

/// Synchronous reply sent from `vmm-main` back to the waiting vCPU thread.
#[derive(Debug, Clone, Copy)]
pub(crate) enum SlowExitReply {
    /// Complete the exit (copying read bytes if applicable) and re-enter `KVM_RUN`.
    Continue([u8; 8]),
    /// VMM entered `Stopping`; exit the vCPU thread immediately without re-entering `KVM_RUN`.
    AbortForStop,
}

/// Terminal outcome reported by a vCPU thread just after dropping [`BoundVcpu`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum VcpuExitOutcome {
    CleanStop,
    GuestEvent(GuestExitEvent),
    Fault(String),
}

/// Message sent from a vCPU thread to `vmm-main`.
pub(crate) enum VcpuMsg {
    SlowExit {
        id: VcpuId,
        kind: SlowExitKind,
    },
    Parked {
        id: VcpuId,
        frozen: Box<FrozenVcpuState>,
    },
    Exited {
        id: VcpuId,
        outcome: VcpuExitOutcome,
    },
}

/// Errors returned when spawning or binding a vCPU thread.
#[derive(Debug, thiserror::Error)]
pub(crate) enum VcpuSpawnError {
    #[error("spawn thread for vCPU {id:?}: {source}")]
    SpawnThread {
        id: VcpuId,
        #[source]
        source: io::Error,
    },
    #[error("bind vCPU {id:?} kick signal: {source}")]
    BindKick {
        id: VcpuId,
        #[source]
        source: KickError,
    },
    #[error("capture initial frozen state for vCPU {id:?}: {source}")]
    InitialFreeze {
        id: VcpuId,
        #[source]
        source: KvmError,
    },
    #[error("vCPU {0:?} startup handshake channel closed unexpectedly")]
    StartupClosed(VcpuId),
}

/// Test-only hook allowing `lifelab` to deterministically hold a vCPU thread before exit.
#[cfg(test)]
pub(crate) struct VcpuTestHold {
    pub(crate) release: std_mpsc::Receiver<()>,
    pub(crate) on_hold: Option<Box<dyn FnOnce() + Send + 'static>>,
}

/// Handle held by `vmm-main` for one spawned vCPU thread.
///
/// `Drop` never blocks on `JoinHandle::join()` (only detaches); clean teardown joins explicitly
/// after receiving [`VcpuMsg::Exited`].
pub(crate) struct VcpuHandle {
    cmd_tx: std_mpsc::Sender<VcpuCmd>,
    slow_reply_tx: std_mpsc::SyncSender<SlowExitReply>,
    kicker: VcpuKicker,
    join: Option<JoinHandle<()>>,
    exited: bool,
}

impl VcpuHandle {
    /// Spawns a dedicated OS thread for `vcpu`, binds `kick_signal`, captures its initial
    /// [`FrozenVcpuState`], and leaves the thread parked awaiting [`VcpuCmd::Resume`].
    pub(crate) fn spawn(
        vcpu: KvmVcpu,
        kick_signal: KickSignal,
        msg_tx: tokio_mpsc::Sender<VcpuMsg>,
        #[cfg(test)] test_hold: Option<VcpuTestHold>,
    ) -> Result<(Self, FrozenVcpuState), VcpuSpawnError> {
        let id = vcpu.id();
        let (cmd_tx, cmd_rx) = std_mpsc::channel();
        let (slow_reply_tx, slow_reply_rx) = std_mpsc::sync_channel(1);
        let (ready_tx, ready_rx) =
            std_mpsc::sync_channel::<Result<(VcpuKicker, Box<FrozenVcpuState>), VcpuSpawnError>>(1);

        let join = thread::Builder::new()
            .name(format!("vcpu-{}", id.raw()))
            .spawn(move || {
                vcpu_thread_main(
                    vcpu,
                    kick_signal,
                    cmd_rx,
                    slow_reply_rx,
                    msg_tx,
                    ready_tx,
                    #[cfg(test)]
                    test_hold,
                );
            })
            .map_err(|source| VcpuSpawnError::SpawnThread { id, source })?;

        match ready_rx.recv() {
            Ok(Ok((kicker, initial_frozen))) => Ok((
                Self {
                    cmd_tx,
                    slow_reply_tx,
                    kicker,
                    join: Some(join),
                    exited: false,
                },
                *initial_frozen,
            )),
            Ok(Err(err)) => {
                let _ = join.join();
                Err(err)
            }
            Err(_) => {
                let _ = join.join();
                Err(VcpuSpawnError::StartupClosed(id))
            }
        }
    }

    pub(crate) fn is_exited(&self) -> bool {
        self.exited
    }

    /// Sends a command and kicks the vCPU thread so a running `KVM_RUN` returns `EINTR`.
    pub(crate) fn send_cmd_and_kick(&self, cmd: VcpuCmd) {
        if self.exited {
            return;
        }
        let _ = self.cmd_tx.send(cmd);
        let _ = self.kicker.kick();
    }

    /// Sends a synchronous reply to an in-flight [`VcpuMsg::SlowExit`].
    pub(crate) fn reply_slow_exit(&self, reply: SlowExitReply) {
        let _ = self.slow_reply_tx.send(reply);
    }

    /// Marks this vCPU exited (after receiving [`VcpuMsg::Exited`]) and joins its thread.
    pub(crate) fn mark_exited_and_join(&mut self) {
        self.exited = true;
        if let Some(handle) = self.join.take() {
            let _ = handle.join();
        }
    }

    /// Synchronously stops and joins this vCPU during pre-run build rollback before `vmm-main`
    /// enters `Owned` (vCPU is guaranteed parked on `cmd_rx.recv()`).
    pub(crate) fn stop_parked_for_rollback(mut self) {
        let _ = self.cmd_tx.send(VcpuCmd::Exit);
        let _ = self.kicker.kick();
        if let Some(handle) = self.join.take() {
            let _ = handle.join();
        }
    }
}

fn vcpu_thread_main(
    vcpu: KvmVcpu,
    kick_signal: KickSignal,
    cmd_rx: std_mpsc::Receiver<VcpuCmd>,
    slow_reply_rx: std_mpsc::Receiver<SlowExitReply>,
    msg_tx: tokio_mpsc::Sender<VcpuMsg>,
    ready_tx: std_mpsc::SyncSender<Result<(VcpuKicker, Box<FrozenVcpuState>), VcpuSpawnError>>,
    #[cfg(test)] mut test_hold: Option<VcpuTestHold>,
) {
    let id = vcpu.id();
    let (mut bound, kicker) = match vcpu.bind_to_current_thread(kick_signal) {
        Ok(pair) => pair,
        Err(source) => {
            let _ = ready_tx.send(Err(VcpuSpawnError::BindKick { id, source }));
            return;
        }
    };

    let initial_frozen = match FrozenVcpuState::capture(bound.vcpu()) {
        Ok(state) => state,
        Err(source) => {
            let _ = ready_tx.send(Err(VcpuSpawnError::InitialFreeze { id, source }));
            return;
        }
    };

    if ready_tx
        .send(Ok((kicker, Box::new(initial_frozen))))
        .is_err()
    {
        return;
    }

    let outcome = run_vcpu_state_machine(id, &mut bound, &cmd_rx, &slow_reply_rx, &msg_tx);

    #[cfg(test)]
    if let Some(hold) = test_hold.take() {
        let _ = hold.release.recv();
        if let Some(check) = hold.on_hold {
            check();
        }
    }

    // Drop `BoundVcpu` (clearing TLS and closing `VcpuFd`) BEFORE reporting `VcpuMsg::Exited`
    // so `vmm-main` observes `AllExited` only after every `VcpuFd` is closed.
    drop(bound);
    let _ = msg_tx.blocking_send(VcpuMsg::Exited { id, outcome });
}

fn run_vcpu_state_machine(
    id: VcpuId,
    bound: &mut BoundVcpu,
    cmd_rx: &std_mpsc::Receiver<VcpuCmd>,
    slow_reply_rx: &std_mpsc::Receiver<SlowExitReply>,
    msg_tx: &tokio_mpsc::Sender<VcpuMsg>,
) -> VcpuExitOutcome {
    'parked: loop {
        match cmd_rx.recv() {
            Ok(VcpuCmd::Resume {
                notify_kvmclock_stop,
            }) => {
                if notify_kvmclock_stop && let Err(err) = bound.vcpu().kvmclock_ctrl() {
                    return VcpuExitOutcome::Fault(format!("KVM_KVMCLOCK_CTRL failed: {err}"));
                }
            }
            Ok(VcpuCmd::ParkAndFreeze) => match FrozenVcpuState::capture(bound.vcpu()) {
                Ok(frozen) => {
                    if msg_tx
                        .blocking_send(VcpuMsg::Parked {
                            id,
                            frozen: Box::new(frozen),
                        })
                        .is_err()
                    {
                        return VcpuExitOutcome::CleanStop;
                    }
                    continue 'parked;
                }
                Err(err) => {
                    return VcpuExitOutcome::Fault(format!("capture frozen vCPU state: {err}"));
                }
            },
            Ok(VcpuCmd::Exit) | Err(_) => return VcpuExitOutcome::CleanStop,
        }

        // Running inner loop: never drains `cmd_rx` immediately after a slow exit; re-enters
        // `KVM_RUN` until `VcpuExit::Interrupted` (`-EINTR`) proves `complete_userspace_io` is
        // completely finished across any multi-fragment MMIO/PIO sequence.
        loop {
            match bound.run() {
                Ok(VcpuExit::IoIn { port, data }) => {
                    let len = u8::try_from(data.len().min(8)).expect("<= 8 fits in u8");
                    if msg_tx
                        .blocking_send(VcpuMsg::SlowExit {
                            id,
                            kind: SlowExitKind::IoIn { port, len },
                        })
                        .is_err()
                    {
                        return VcpuExitOutcome::CleanStop;
                    }
                    match slow_reply_rx.recv() {
                        Ok(SlowExitReply::Continue(buf)) => {
                            let n = usize::from(len);
                            data[..n].copy_from_slice(&buf[..n]);
                        }
                        Ok(SlowExitReply::AbortForStop) | Err(_) => {
                            return VcpuExitOutcome::CleanStop;
                        }
                    }
                }
                Ok(VcpuExit::IoOut { port, data }) => {
                    let mut buf = [0u8; 8];
                    let n = data.len().min(8);
                    buf[..n].copy_from_slice(&data[..n]);
                    let len = u8::try_from(n).expect("<= 8 fits in u8");
                    if msg_tx
                        .blocking_send(VcpuMsg::SlowExit {
                            id,
                            kind: SlowExitKind::IoOut {
                                port,
                                data: buf,
                                len,
                            },
                        })
                        .is_err()
                    {
                        return VcpuExitOutcome::CleanStop;
                    }
                    match slow_reply_rx.recv() {
                        Ok(SlowExitReply::Continue(_)) => {}
                        Ok(SlowExitReply::AbortForStop) | Err(_) => {
                            return VcpuExitOutcome::CleanStop;
                        }
                    }
                }
                Ok(VcpuExit::MmioRead { addr, data }) => {
                    let len = u8::try_from(data.len().min(8)).expect("<= 8 fits in u8");
                    if msg_tx
                        .blocking_send(VcpuMsg::SlowExit {
                            id,
                            kind: SlowExitKind::MmioRead { addr, len },
                        })
                        .is_err()
                    {
                        return VcpuExitOutcome::CleanStop;
                    }
                    match slow_reply_rx.recv() {
                        Ok(SlowExitReply::Continue(buf)) => {
                            let n = usize::from(len);
                            data[..n].copy_from_slice(&buf[..n]);
                        }
                        Ok(SlowExitReply::AbortForStop) | Err(_) => {
                            return VcpuExitOutcome::CleanStop;
                        }
                    }
                }
                Ok(VcpuExit::MmioWrite { addr, data }) => {
                    let mut buf = [0u8; 8];
                    let n = data.len().min(8);
                    buf[..n].copy_from_slice(&data[..n]);
                    let len = u8::try_from(n).expect("<= 8 fits in u8");
                    if msg_tx
                        .blocking_send(VcpuMsg::SlowExit {
                            id,
                            kind: SlowExitKind::MmioWrite {
                                addr,
                                data: buf,
                                len,
                            },
                        })
                        .is_err()
                    {
                        return VcpuExitOutcome::CleanStop;
                    }
                    match slow_reply_rx.recv() {
                        Ok(SlowExitReply::Continue(_)) => {}
                        Ok(SlowExitReply::AbortForStop) | Err(_) => {
                            return VcpuExitOutcome::CleanStop;
                        }
                    }
                }
                Ok(VcpuExit::Again) => {}
                Ok(VcpuExit::Interrupted) => {
                    let mut pending_park = false;
                    let mut pending_exit = false;
                    loop {
                        match cmd_rx.try_recv() {
                            Ok(VcpuCmd::Exit) => pending_exit = true,
                            Ok(VcpuCmd::ParkAndFreeze) => pending_park = true,
                            Ok(VcpuCmd::Resume { .. }) => pending_park = false,
                            Err(std_mpsc::TryRecvError::Empty) => break,
                            Err(std_mpsc::TryRecvError::Disconnected) => {
                                pending_exit = true;
                                break;
                            }
                        }
                    }
                    if pending_exit {
                        return VcpuExitOutcome::CleanStop;
                    }
                    if pending_park {
                        match FrozenVcpuState::capture(bound.vcpu()) {
                            Ok(frozen) => {
                                if msg_tx
                                    .blocking_send(VcpuMsg::Parked {
                                        id,
                                        frozen: Box::new(frozen),
                                    })
                                    .is_err()
                                {
                                    return VcpuExitOutcome::CleanStop;
                                }
                                continue 'parked;
                            }
                            Err(err) => {
                                return VcpuExitOutcome::Fault(format!(
                                    "capture frozen vCPU state: {err}"
                                ));
                            }
                        }
                    }
                }
                Ok(VcpuExit::Shutdown) => {
                    return VcpuExitOutcome::GuestEvent(GuestExitEvent::TripleFault);
                }
                Ok(VcpuExit::SystemEvent { event_type }) => {
                    return match event_type {
                        KVM_SYSTEM_EVENT_SHUTDOWN => {
                            VcpuExitOutcome::GuestEvent(GuestExitEvent::PowerOff)
                        }
                        KVM_SYSTEM_EVENT_RESET => {
                            VcpuExitOutcome::GuestEvent(GuestExitEvent::Reboot)
                        }
                        KVM_SYSTEM_EVENT_CRASH => {
                            VcpuExitOutcome::GuestEvent(GuestExitEvent::Crash)
                        }
                        other => VcpuExitOutcome::Fault(format!(
                            "unexpected KVM_EXIT_SYSTEM_EVENT type {other}"
                        )),
                    };
                }
                Ok(VcpuExit::Hlt) => {
                    return VcpuExitOutcome::GuestEvent(GuestExitEvent::PowerOff);
                }
                Ok(VcpuExit::FailEntry {
                    hardware_entry_failure_reason,
                    cpu,
                }) => {
                    return VcpuExitOutcome::Fault(format!(
                        "KVM_EXIT_FAIL_ENTRY reason={hardware_entry_failure_reason:#x} cpu={cpu}"
                    ));
                }
                Ok(VcpuExit::InternalError) => {
                    return VcpuExitOutcome::Fault("KVM_EXIT_INTERNAL_ERROR".to_owned());
                }
                Ok(VcpuExit::Unhandled { reason }) => {
                    return VcpuExitOutcome::Fault(format!("unhandled KVM exit: {reason}"));
                }
                Err(err) => {
                    return VcpuExitOutcome::Fault(format!("KVM_RUN failed: {err}"));
                }
            }
        }
    }
}

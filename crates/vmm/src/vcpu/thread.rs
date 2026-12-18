//! Dedicated vCPU thread runner with single-loop convergence and slow-path forwarding.

use std::io;
use std::thread::{self, JoinHandle};

use kvm_bindings::{KVM_SYSTEM_EVENT_CRASH, KVM_SYSTEM_EVENT_RESET, KVM_SYSTEM_EVENT_SHUTDOWN};
use primitive::VcpuId;
use tokio::sync::mpsc;

use crate::kvm::{KickSignal, KvmVcpu, VcpuExit};
use crate::lifecycle::{FaultFact, GuestExitEvent, StopCause};
use crate::vcpu::run_target::{RunTarget, RunTargetReader};
use crate::vcpu::{SlowAccess, SlowExit, VcpuReport};

struct ExitedGuard {
    vcpu: VcpuId,
    reports: mpsc::Sender<VcpuReport>,
}

impl Drop for ExitedGuard {
    fn drop(&mut self) {
        let _ = self.reports.blocking_send(VcpuReport::Exited {
            vcpu: self.vcpu,
            panicked: thread::panicking(),
        });
    }
}

/// Maps non-slow-path, non-`Interrupted`, non-`Again` vCPU exits into a lifecycle [`StopCause`].
///
/// Returns `None` for slow-path I/O exits, [`VcpuExit::Interrupted`], and [`VcpuExit::Again`],
/// which are handled by the vCPU loop directly.
pub(crate) fn stop_cause(vcpu: VcpuId, exit: &VcpuExit<'_>) -> Option<StopCause> {
    match exit {
        VcpuExit::IoIn { .. }
        | VcpuExit::IoOut { .. }
        | VcpuExit::MmioRead { .. }
        | VcpuExit::MmioWrite { .. }
        | VcpuExit::Interrupted
        | VcpuExit::Again => None,
        VcpuExit::Shutdown => Some(StopCause::Guest(GuestExitEvent::TripleFault)),
        VcpuExit::SystemEvent { event_type } => Some(match *event_type {
            KVM_SYSTEM_EVENT_SHUTDOWN => StopCause::Guest(GuestExitEvent::Poweroff),
            KVM_SYSTEM_EVENT_RESET => StopCause::Guest(GuestExitEvent::Reset),
            KVM_SYSTEM_EVENT_CRASH => StopCause::Guest(GuestExitEvent::Crash),
            other => StopCause::Fault(FaultFact::VcpuUnhandledExit {
                vcpu,
                reason: format!("system event {other}"),
            }),
        }),
        VcpuExit::FailEntry {
            hardware_entry_failure_reason,
            ..
        } => Some(StopCause::Fault(FaultFact::VcpuFailEntry {
            vcpu,
            reason: *hardware_entry_failure_reason,
        })),
        VcpuExit::InternalError => Some(StopCause::Fault(FaultFact::VcpuInternalError { vcpu })),
        VcpuExit::Unhandled { reason } => Some(StopCause::Fault(FaultFact::VcpuUnhandledExit {
            vcpu,
            reason: reason.clone(),
        })),
        VcpuExit::Hlt => Some(StopCause::Fault(FaultFact::VcpuUnhandledExit {
            vcpu,
            reason: "hlt with in-kernel irqchip".to_owned(),
        })),
    }
}

/// Spawns the dedicated OS thread driving `vcpu` until `target` becomes [`RunTarget::Exit`].
pub(crate) fn spawn_vcpu(
    vcpu: KvmVcpu,
    signal: KickSignal,
    target: RunTargetReader,
    reports: mpsc::Sender<VcpuReport>,
) -> io::Result<JoinHandle<()>> {
    let id = vcpu.id();
    thread::Builder::new()
        .name(format!("vcpu-{}", id.raw()))
        .spawn(move || run_vcpu_thread(vcpu, signal, target, reports))
}

fn forward_slow_exit(
    vcpu: VcpuId,
    access: SlowAccess,
    reports: &mpsc::Sender<VcpuReport>,
) -> Option<Result<Vec<u8>, oneshot::RecvError>> {
    let (reply, rx) = oneshot::channel();
    reports
        .blocking_send(VcpuReport::SlowExit(SlowExit {
            vcpu,
            access,
            reply,
        }))
        .ok()?;
    Some(rx.recv())
}

fn fill_read_reply(data: &mut [u8], reply: Result<Vec<u8>, oneshot::RecvError>) {
    match reply {
        Ok(bytes) if bytes.len() == data.len() => data.copy_from_slice(&bytes),
        _ => data.fill(0xff),
    }
}

fn run_vcpu_thread(
    vcpu: KvmVcpu,
    signal: KickSignal,
    target: RunTargetReader,
    reports: mpsc::Sender<VcpuReport>,
) {
    let id = vcpu.id();
    // Declared first so it drops last, after `BoundVcpu` unbinds TLS and closes the vCPU fd.
    let _exited_guard = ExitedGuard {
        vcpu: id,
        reports: reports.clone(),
    };

    let Ok((mut bound, kicker)) = vcpu.bind_to_current_thread(signal) else {
        let _ = reports.blocking_send(VcpuReport::Stop {
            vcpu: id,
            cause: StopCause::Fault(FaultFact::VcpuBindFailed { vcpu: id }),
        });
        return;
    };

    if reports
        .blocking_send(VcpuReport::Started { vcpu: id, kicker })
        .is_err()
    {
        return;
    }

    loop {
        let cause = match bound.run() {
            Ok(VcpuExit::IoIn { port, data }) => {
                let access = SlowAccess::PioRead {
                    port,
                    len: data.len(),
                };
                let Some(reply) = forward_slow_exit(id, access, &reports) else {
                    return;
                };
                fill_read_reply(data, reply);
                continue;
            }
            Ok(VcpuExit::IoOut { port, data }) => {
                let access = SlowAccess::PioWrite {
                    port,
                    data: data.to_vec(),
                };
                if forward_slow_exit(id, access, &reports).is_none() {
                    return;
                }
                continue;
            }
            Ok(VcpuExit::MmioRead { addr, data }) => {
                let access = SlowAccess::MmioRead {
                    addr,
                    len: data.len(),
                };
                let Some(reply) = forward_slow_exit(id, access, &reports) else {
                    return;
                };
                fill_read_reply(data, reply);
                continue;
            }
            Ok(VcpuExit::MmioWrite { addr, data }) => {
                let access = SlowAccess::MmioWrite {
                    addr,
                    data: data.to_vec(),
                };
                if forward_slow_exit(id, access, &reports).is_none() {
                    return;
                }
                continue;
            }
            Ok(VcpuExit::Interrupted) => match target.get() {
                RunTarget::Run => continue,
                RunTarget::Exit => return,
            },
            Ok(VcpuExit::Again) => continue,
            Ok(other) => stop_cause(id, &other)
                .expect("slow-path, Interrupted, and Again exits are handled in earlier arms"),
            Err(err) => StopCause::Fault(FaultFact::VcpuRunFailed {
                vcpu: id,
                errno: err.source.errno(),
            }),
        };

        if reports
            .blocking_send(VcpuReport::Stop { vcpu: id, cause })
            .is_err()
        {
            return;
        }
        target.wait_for_exit();
        return;
    }
}

#[cfg(test)]
mod tests {
    use kvm_bindings::{KVM_SYSTEM_EVENT_CRASH, KVM_SYSTEM_EVENT_RESET, KVM_SYSTEM_EVENT_SHUTDOWN};
    use primitive::{PioPort, VcpuId};
    use tokio::sync::mpsc;

    use super::{spawn_vcpu, stop_cause};
    use crate::kvm::{KickSignal, VcpuExit, VcpuKicker};
    use crate::lifecycle::{FaultFact, GuestExitEvent, StopCause};
    use crate::vcpu::{REPORTS_PER_VCPU, SlowAccess, SlowExit, VcpuReport};
    use crate::{kvm, vcpu};

    fn recv_started(rx: &mut mpsc::Receiver<VcpuReport>) -> VcpuKicker {
        match rx.blocking_recv().unwrap() {
            VcpuReport::Started { vcpu, kicker } => {
                assert_eq!(vcpu, VcpuId::new(0));
                kicker
            }
            _ => panic!("expected Started report"),
        }
    }

    fn recv_slow(rx: &mut mpsc::Receiver<VcpuReport>) -> SlowExit {
        match rx.blocking_recv().unwrap() {
            VcpuReport::SlowExit(slow) => slow,
            _ => panic!("expected SlowExit report"),
        }
    }

    fn recv_clean_exit(rx: &mut mpsc::Receiver<VcpuReport>) {
        match rx.blocking_recv().unwrap() {
            VcpuReport::Exited { vcpu, panicked } => {
                assert_eq!(vcpu, VcpuId::new(0));
                assert!(!panicked);
            }
            _ => panic!("expected Exited report"),
        }
    }

    #[test]
    fn slow_path_pio_out_and_clean_exit() {
        // mov dx, 0x3f8; mov al, 'A'; out dx, al; hlt
        let code = [0xba, 0xf8, 0x03, 0xb0, 0x41, 0xee, 0xf4];
        let (_vm, _page, vcpu) = kvm::setup_real_mode_vcpu(&code);
        let (writer, reader) = vcpu::run_target_slot();
        let (tx, mut rx) = mpsc::channel(REPORTS_PER_VCPU);
        let handle = spawn_vcpu(vcpu, KickSignal::install().unwrap(), reader, tx).unwrap();

        let kicker = recv_started(&mut rx);
        let slow = recv_slow(&mut rx);
        assert_eq!(
            slow.access,
            SlowAccess::PioWrite {
                port: PioPort::new(0x3f8),
                data: vec![0x41],
            }
        );
        slow.reply.send(Vec::new()).unwrap();

        writer.set_exit();
        let _ = kicker.kick();
        recv_clean_exit(&mut rx);
        handle.join().unwrap();
    }

    #[test]
    fn slow_path_pio_in_then_out_roundtrip() {
        // mov dx, 0x3f8; in al, dx; mov dx, 0x3f9; out dx, al; hlt
        let code = [0xba, 0xf8, 0x03, 0xec, 0xba, 0xf9, 0x03, 0xee, 0xf4];
        let (_vm, _page, vcpu) = kvm::setup_real_mode_vcpu(&code);
        let (writer, reader) = vcpu::run_target_slot();
        let (tx, mut rx) = mpsc::channel(REPORTS_PER_VCPU);
        let handle = spawn_vcpu(vcpu, KickSignal::install().unwrap(), reader, tx).unwrap();

        let kicker = recv_started(&mut rx);
        let read = recv_slow(&mut rx);
        assert_eq!(
            read.access,
            SlowAccess::PioRead {
                port: PioPort::new(0x3f8),
                len: 1,
            }
        );
        read.reply.send(vec![0x5a]).unwrap();

        let write = recv_slow(&mut rx);
        assert_eq!(
            write.access,
            SlowAccess::PioWrite {
                port: PioPort::new(0x3f9),
                data: vec![0x5a],
            }
        );
        write.reply.send(Vec::new()).unwrap();

        writer.set_exit();
        let _ = kicker.kick();
        recv_clean_exit(&mut rx);
        handle.join().unwrap();
    }

    #[test]
    fn stop_cause_maps_exit_variants() {
        let v0 = VcpuId::new(0);
        let cases = [
            (VcpuExit::Interrupted, None),
            (VcpuExit::Again, None),
            (
                VcpuExit::Shutdown,
                Some(StopCause::Guest(GuestExitEvent::TripleFault)),
            ),
            (
                VcpuExit::SystemEvent {
                    event_type: KVM_SYSTEM_EVENT_SHUTDOWN,
                },
                Some(StopCause::Guest(GuestExitEvent::Poweroff)),
            ),
            (
                VcpuExit::SystemEvent {
                    event_type: KVM_SYSTEM_EVENT_RESET,
                },
                Some(StopCause::Guest(GuestExitEvent::Reset)),
            ),
            (
                VcpuExit::SystemEvent {
                    event_type: KVM_SYSTEM_EVENT_CRASH,
                },
                Some(StopCause::Guest(GuestExitEvent::Crash)),
            ),
            (
                VcpuExit::SystemEvent { event_type: 99 },
                Some(StopCause::Fault(FaultFact::VcpuUnhandledExit {
                    vcpu: v0,
                    reason: "system event 99".to_owned(),
                })),
            ),
            (
                VcpuExit::FailEntry {
                    hardware_entry_failure_reason: 0x8000_0021,
                    cpu: 0,
                },
                Some(StopCause::Fault(FaultFact::VcpuFailEntry {
                    vcpu: v0,
                    reason: 0x8000_0021,
                })),
            ),
            (
                VcpuExit::InternalError,
                Some(StopCause::Fault(FaultFact::VcpuInternalError { vcpu: v0 })),
            ),
            (
                VcpuExit::Unhandled {
                    reason: "Debug".to_owned(),
                },
                Some(StopCause::Fault(FaultFact::VcpuUnhandledExit {
                    vcpu: v0,
                    reason: "Debug".to_owned(),
                })),
            ),
            (
                VcpuExit::Hlt,
                Some(StopCause::Fault(FaultFact::VcpuUnhandledExit {
                    vcpu: v0,
                    reason: "hlt with in-kernel irqchip".to_owned(),
                })),
            ),
        ];
        for (exit, expected) in cases {
            assert_eq!(stop_cause(v0, &exit), expected);
        }
    }
}

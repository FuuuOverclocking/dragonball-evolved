//! Cross-thread vCPU kick protocol using a real-time signal and `kvm_run.immediate_exit`.
//!
//! Protocol:
//! 1. The requester publishes its request (e.g. channel send or atomic store) and then calls
//!    [`VcpuKicker::kick`].
//! 2. The signal handler on the vCPU thread sets the thread-bound `kvm_run.immediate_exit` flag to
//!    `1`. If the vCPU is in guest mode, `KVM_RUN` returns `EINTR`; if it is in userspace, the
//!    next `KVM_RUN` immediately returns `EINTR`.
//! 3. [`KvmVcpu::run`] clears `immediate_exit` only on `EINTR` (never on normal exits), and the
//!    vCPU loop re-checks pending requests on every [`VcpuExit::Interrupted`]. A kick arriving
//!    between clearing and checking can cause at most one extra `Interrupted`, never a lost
//!    wakeup.

use std::cell::Cell;
use std::marker::PhantomData;
use std::ptr;
use std::sync::atomic::{self, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use libc::{c_int, c_void, siginfo_t};
use vmm_sys_util::signal::{self, SIGRTMIN};

use crate::kvm::error::KvmError;
use crate::kvm::vcpu::{KvmVcpu, VcpuExit};

thread_local! {
    // Const-initialized raw pointer with no destructor so reading it inside the signal handler
    // is async-signal-safe.
    static IMMEDIATE_EXIT: Cell<*const AtomicU8> = const { Cell::new(ptr::null()) };
}

extern "C" fn handle_kick(_: c_int, _: *mut siginfo_t, _: *mut c_void) {
    let flag = IMMEDIATE_EXIT.get();
    if !flag.is_null() {
        // SAFETY: `BoundVcpu::drop` clears `IMMEDIATE_EXIT` before dropping `KvmVcpu`, so a
        // non-null pointer always refers to the live `kvm_run.immediate_exit` byte on this thread.
        unsafe { (*flag).store(1, Ordering::Relaxed) };
    }
}

/// Proof that the process-wide kick signal handler is installed.
#[derive(Debug, Clone, Copy)]
pub(crate) struct KickSignal {
    signum: c_int,
}

impl KickSignal {
    /// Installs the handler for `SIGRTMIN` (idempotent: re-installing the same handler is
    /// harmless).
    pub(crate) fn install() -> Result<Self, KickError> {
        let signum = SIGRTMIN();
        signal::register_signal_handler(signum, handle_kick).map_err(KickError::InstallHandler)?;
        Ok(Self { signum })
    }
}

/// Error returned while setting up vCPU kick signaling or binding a vCPU to a thread.
#[derive(Debug, thiserror::Error)]
pub(crate) enum KickError {
    #[error("install vCPU kick signal handler: {0}")]
    InstallHandler(vmm_sys_util::errno::Error),
    #[error("unblock vCPU kick signal: {0}")]
    UnblockSignal(vmm_sys_util::signal::Error),
    #[error("current thread already has a bound vCPU")]
    ThreadAlreadyBound,
}

/// A vCPU bound to the current thread; `!Send` so the signal target stays valid.
pub(crate) struct BoundVcpu {
    vcpu: KvmVcpu,
    target: Arc<Mutex<Option<libc::pthread_t>>>,
    _not_send: PhantomData<*const ()>,
}

impl KvmVcpu {
    /// Binds this vCPU to the current thread so [`VcpuKicker::kick`] can interrupt `KVM_RUN`.
    pub(crate) fn bind_to_current_thread(
        mut self,
        signal: KickSignal,
    ) -> Result<(BoundVcpu, VcpuKicker), KickError> {
        if !IMMEDIATE_EXIT.get().is_null() {
            return Err(KickError::ThreadAlreadyBound);
        }
        signal::unblock_signal(signal.signum).map_err(KickError::UnblockSignal)?;

        let flag = self.immediate_exit_ptr();
        IMMEDIATE_EXIT.set(flag);
        atomic::compiler_fence(Ordering::SeqCst);

        // SAFETY: `pthread_self` has no preconditions and returns the calling thread's ID.
        let tid = unsafe { libc::pthread_self() };
        let target = Arc::new(Mutex::new(Some(tid)));

        let bound = BoundVcpu {
            vcpu: self,
            target: Arc::clone(&target),
            _not_send: PhantomData,
        };
        let kicker = VcpuKicker {
            target,
            signum: signal.signum,
        };
        Ok((bound, kicker))
    }
}

impl BoundVcpu {
    pub(crate) fn run(&mut self) -> Result<VcpuExit<'_>, KvmError> {
        self.vcpu.run()
    }

    pub(crate) fn vcpu(&self) -> &KvmVcpu {
        &self.vcpu
    }

    pub(crate) fn vcpu_mut(&mut self) -> &mut KvmVcpu {
        &mut self.vcpu
    }
}

impl Drop for BoundVcpu {
    fn drop(&mut self) {
        // Prevent any future `kick()` from targeting this thread before clearing TLS and
        // letting `self.vcpu` unmap `kvm_run`.
        {
            let mut target = self.target.lock().unwrap_or_else(PoisonError::into_inner);
            *target = None;
        }
        IMMEDIATE_EXIT.set(ptr::null());
        atomic::compiler_fence(Ordering::SeqCst);
    }
}

/// Cloneable, `Send + Sync` capability to kick one bound vCPU.
#[derive(Clone)]
pub(crate) struct VcpuKicker {
    target: Arc<Mutex<Option<libc::pthread_t>>>,
    signum: c_int,
}

impl VcpuKicker {
    /// Sends the kick signal to the bound vCPU thread.
    ///
    /// Returns `false` if the vCPU is no longer bound (its thread may have exited).
    pub(crate) fn kick(&self) -> bool {
        let target = self.target.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(tid) = *target else {
            return false;
        };
        // SAFETY: `BoundVcpu` is `!Send` and sets `target` to `None` under this mutex before
        // leaving its thread, so `tid` refers to a live thread while the lock is held.
        unsafe { libc::pthread_kill(tid, self.signum) == 0 }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Barrier, mpsc};
    use std::thread;
    use std::time::{Duration, Instant};

    use primitive::VcpuId;

    use super::{KickError, KickSignal, VcpuKicker};
    use crate::kvm::context::KvmContext;
    use crate::kvm::vcpu::{self, VcpuExit};
    use crate::kvm::vm::KvmVm;

    // `jmp $`: tight infinite loop in real mode.
    const JMP_SELF: [u8; 2] = [0xeb, 0xfe];

    fn assert_send_sync<T: Send + Sync>() {}

    #[test]
    fn vcpu_kicker_is_send_and_sync() {
        assert_send_sync::<VcpuKicker>();
    }

    #[test]
    fn kick_interrupts_running_guest() {
        let signal = KickSignal::install().unwrap();
        let (_vm, _page, vcpu) = vcpu::tests::setup_real_mode_vcpu(&JMP_SELF);
        let (tx, rx) = mpsc::channel();
        let finished = AtomicBool::new(false);

        thread::scope(|s| {
            let handle = s.spawn(|| {
                let (mut bound, kicker) = vcpu.bind_to_current_thread(signal).unwrap();
                tx.send(kicker).unwrap();
                match bound.run().unwrap() {
                    VcpuExit::Interrupted => {}
                    other => panic!("expected Interrupted, got {other:?}"),
                }
                finished.store(true, Ordering::Release);
            });

            let kicker = rx.recv().unwrap();
            let start = Instant::now();
            while !finished.load(Ordering::Acquire) {
                assert!(
                    start.elapsed() < Duration::from_secs(5),
                    "timed out waiting for kicked vCPU to exit"
                );
                let _ = kicker.kick();
                thread::sleep(Duration::from_millis(1));
            }
            handle.join().unwrap();
        });
    }

    #[test]
    fn kick_before_run_is_not_lost() {
        let signal = KickSignal::install().unwrap();
        let (_vm, _page, vcpu) = vcpu::tests::setup_real_mode_vcpu(&JMP_SELF);
        let (tx, rx) = mpsc::channel();
        let barrier = Barrier::new(2);

        thread::scope(|s| {
            let handle = s.spawn(|| {
                let (mut bound, kicker) = vcpu.bind_to_current_thread(signal).unwrap();
                tx.send(kicker).unwrap();
                barrier.wait();
                match bound.run().unwrap() {
                    VcpuExit::Interrupted => {}
                    other => panic!("expected Interrupted on first run, got {other:?}"),
                }
            });

            let kicker = rx.recv().unwrap();
            assert!(kicker.kick());
            barrier.wait();
            handle.join().unwrap();
        });
    }

    #[test]
    fn kick_after_unbind_returns_false() {
        let signal = KickSignal::install().unwrap();
        let (_vm, _page, vcpu) = vcpu::tests::setup_real_mode_vcpu(&JMP_SELF);
        let (tx, rx) = mpsc::channel();

        thread::scope(|s| {
            let handle = s.spawn(|| {
                let (bound, kicker) = vcpu.bind_to_current_thread(signal).unwrap();
                tx.send(kicker).unwrap();
                drop(bound);
            });

            let kicker = rx.recv().unwrap();
            handle.join().unwrap();
            assert!(!kicker.kick());
        });
    }

    #[test]
    fn bind_twice_on_same_thread_fails() {
        let signal = KickSignal::install().unwrap();
        let ctx = KvmContext::from_dev_path("/dev/kvm").unwrap();
        let vm = KvmVm::create(&ctx).unwrap().create_irqchip().unwrap();
        let vcpu0 = vm.create_vcpu(VcpuId::new(0)).unwrap();
        let vcpu1 = vm.create_vcpu(VcpuId::new(1)).unwrap();

        let (_bound0, _kicker0) = vcpu0.bind_to_current_thread(signal).unwrap();
        let err = vcpu1.bind_to_current_thread(signal).err().unwrap();
        assert!(
            matches!(err, KickError::ThreadAlreadyBound),
            "expected ThreadAlreadyBound, got {err:?}"
        );
    }
}

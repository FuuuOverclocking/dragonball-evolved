//! Owned vCPU workers. Kicks cannot be lost between the mode check and KVM_RUN.

use std::cell::Cell;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, mpsc};
use std::thread::{self, JoinHandle};

use anyhow::{Context, Result, anyhow, ensure};
use kvm_bindings::*;
use kvm_ioctls::{Cap, Kvm, VcpuExit, VcpuFd};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc::UnboundedSender;

use crate::lifecycle::{GuestExitEvent, VcpuFault, VcpuId, VcpuReport};

thread_local! {
    // Initialized before the signal is unblocked. Const TLS uses no allocation
    // or locks in the signal handler. Only this thread owns the run mapping.
    static KICK_BYTE: Cell<*const AtomicU8> = const { Cell::new(std::ptr::null()) };
}

fn kick_signal() -> i32 {
    libc::SIGRTMIN() + 1
}

extern "C" fn kick_handler(_: i32) {
    KICK_BYTE.with(|byte| {
        let ptr = byte.get();
        if !ptr.is_null() {
            // SAFETY: the pointer is live until the signal is blocked at exit.
            unsafe {
                (*ptr).store(1, Ordering::SeqCst);
            }
        }
    });
}

fn install_handler() -> Result<()> {
    static HANDLER: OnceLock<Result<(), i32>> = OnceLock::new();
    HANDLER
        .get_or_init(|| {
            // SAFETY: initialized sigaction and valid signal number. No SA_RESTART:
            // KVM_RUN must return EINTR when the signal arrives in the kernel.
            unsafe {
                let mut action: libc::sigaction = std::mem::zeroed();
                action.sa_sigaction = kick_handler as *const () as usize;
                libc::sigemptyset(&mut action.sa_mask);
                if libc::sigaction(kick_signal(), &action, std::ptr::null_mut()) < 0 {
                    Err(std::io::Error::last_os_error()
                        .raw_os_error()
                        .unwrap_or(libc::EINVAL))
                } else {
                    Ok(())
                }
            }
        })
        .map_err(|errno| std::io::Error::from_raw_os_error(errno).into())
}

fn signal_mask(how: i32) -> Result<()> {
    // SAFETY: the set is initialized and only affects this thread's mask.
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, kick_signal());
        let error = libc::pthread_sigmask(how, &set, std::ptr::null_mut());
        if error != 0 {
            return Err(std::io::Error::from_raw_os_error(error).into());
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InspectionState {
    Ready,
    IncompleteIo,
    Panicked,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Park,
    Run,
    Frozen(InspectionState),
    Faulted(InspectionState),
    Exit,
}

#[derive(Debug, thiserror::Error)]
#[error("vCPU parking interrupted by explicit exit")]
pub(crate) struct ParkInterrupted;

enum Inspection {
    Record(mpsc::Sender<Result<VcpuRecord>>),
    ArmTimer(LapicTimer, mpsc::Sender<Result<()>>),
    ConfirmParked(mpsc::Sender<Result<()>>),
}

impl Inspection {
    fn reject(self, message: &str) {
        match self {
            Self::Record(reply) => {
                let _ = reply.send(Err(anyhow!("{message}")));
            }
            Self::ArmTimer(_, reply) => {
                let _ = reply.send(Err(anyhow!("{message}")));
            }
            Self::ConfirmParked(reply) => {
                let error = if message == "vCPU exited before inspection"
                    || message == "vCPU is not available for inspection"
                {
                    ParkInterrupted.into()
                } else {
                    anyhow!("{message}")
                };
                let _ = reply.send(Err(error));
            }
        }
    }
}

struct Control {
    mode: Mode,
    epoch: u64,
    inspect: VecDeque<Inspection>,
    // musl pthread_t is a non-Send pointer. This opaque token is never
    // dereferenced, and is retired under this lock before the worker returns.
    tid: Option<usize>,
}

struct Shared {
    // Only mode, signal identity and queues are protected, never kernel/device IO.
    control: Mutex<Control>,
    wake: Condvar,
}

impl Shared {
    fn set_mode(&self, mode: Mode) {
        let mut control = self.control.lock().unwrap_or_else(|e| e.into_inner());
        match control.mode {
            Mode::Exit => return,
            Mode::Frozen(_) | Mode::Faulted(_) if mode != Mode::Exit => return,
            _ => {}
        }
        control.mode = mode;
        control.epoch = control.epoch.wrapping_add(1);
        self.wake.notify_one();
        if let Some(tid) = control.tid {
            // Hold the short control lock through the signal: the worker cannot
            // retire its identity and return between the check and pthread_kill.
            // The handler sets immediate_exit even before KVM_RUN is entered.
            unsafe {
                libc::pthread_kill(tid as libc::pthread_t, kick_signal());
            }
        }
    }

    fn freeze(&self, mode: Mode) {
        let mut control = self.control.lock().unwrap_or_else(|e| e.into_inner());
        if control.mode != Mode::Exit {
            control.mode = mode;
        }
    }
}

/// An exclusive worker owner, not an fd owner. Drop only requests exit; the
/// thread keeps its fd and IO closure (including bus/memory owners) until exit.
/// Explicit join is required to prove reclamation, even after an Exited report.
pub struct VcpuHandle {
    thread: Option<JoinHandle<()>>,
    shared: Arc<Shared>,
}

/// A cloneable stop-only capability, with no execution or inspection authority.
#[derive(Clone)]
pub(crate) struct VcpuStopHandle {
    shared: Arc<Shared>,
}

impl VcpuStopHandle {
    pub(crate) fn park(&self) {
        self.shared.set_mode(Mode::Park);
    }

    pub(crate) fn freeze(&self) {
        self.shared.set_mode(Mode::Frozen(InspectionState::Ready));
    }

    pub(crate) fn exit(&self) {
        self.shared.set_mode(Mode::Exit);
    }
}

pub enum IoExit<'a> {
    PioRead(u16, &'a mut [u8]),
    PioWrite(u16, &'a [u8]),
    MmioRead(u64, &'a mut [u8]),
    MmioWrite(u64, &'a [u8]),
}

#[derive(Clone)]
pub struct StateCapabilities {
    pub msr_indices: Vec<u32>,
    pub xsave_bytes: usize,
    pub xsave2: bool,
    pub xcrs: bool,
    pub tsc_control: bool,
}

impl StateCapabilities {
    pub fn discover(kvm: &Kvm) -> Result<Self> {
        let xsave2 = kvm.check_extension_int(Cap::Xsave2);
        Ok(Self {
            msr_indices: kvm.get_msr_index_list()?.as_slice().to_vec(),
            xsave_bytes: if xsave2 > 0 {
                xsave2 as usize
            } else {
                std::mem::size_of::<kvm_xsave>()
            },
            xsave2: xsave2 > 0,
            xcrs: kvm.check_extension(Cap::Xcrs),
            tsc_control: kvm.check_extension(Cap::TscControl),
        })
    }
}

#[derive(Serialize, Deserialize)]
pub struct FpuRecord {
    fpr: [[u8; 16]; 8],
    fcw: u16,
    fsw: u16,
    ftwx: u8,
    last_opcode: u16,
    last_ip: u64,
    last_dp: u64,
    xmm: [[u8; 16]; 16],
    mxcsr: u32,
}

impl From<kvm_fpu> for FpuRecord {
    fn from(v: kvm_fpu) -> Self {
        Self {
            fpr: v.fpr,
            fcw: v.fcw,
            fsw: v.fsw,
            ftwx: v.ftwx,
            last_opcode: v.last_opcode,
            last_ip: v.last_ip,
            last_dp: v.last_dp,
            xmm: v.xmm,
            mxcsr: v.mxcsr,
        }
    }
}
impl From<&FpuRecord> for kvm_fpu {
    fn from(v: &FpuRecord) -> Self {
        Self {
            fpr: v.fpr,
            fcw: v.fcw,
            fsw: v.fsw,
            ftwx: v.ftwx,
            last_opcode: v.last_opcode,
            last_ip: v.last_ip,
            last_dp: v.last_dp,
            xmm: v.xmm,
            mxcsr: v.mxcsr,
            ..Self::default()
        }
    }
}

/// Pure guest state; no host fd, pointer, channel, or thread identity.
#[derive(Serialize, Deserialize)]
pub struct VcpuRecord {
    pub id: VcpuId,
    pub cpuid: Vec<kvm_cpuid_entry2>,
    pub regs: kvm_regs,
    pub sregs: kvm_sregs,
    pub fpu: FpuRecord,
    pub xsave: Vec<u32>,
    pub xcrs: Option<kvm_xcrs>,
    pub msrs: Vec<kvm_msr_entry>,
    pub lapic: kvm_lapic_state,
    pub mp: kvm_mp_state,
    pub events: kvm_vcpu_events,
    pub debug: kvm_debugregs,
    pub tsc_khz: u32,
}

const APIC_LVTT: usize = 0x320;
const APIC_TMICT: usize = 0x380;
const APIC_TMCCT: usize = 0x390;
const APIC_TDCR: usize = 0x3e0;
const MSR_TSC: u32 = 0x10;
const MSR_TSC_DEADLINE: u32 = 0x6e0;

fn lapic_read(lapic: &kvm_lapic_state, offset: usize) -> u32 {
    u32::from_le_bytes(std::array::from_fn(|i| lapic.regs[offset + i] as u8))
}

fn lapic_write(lapic: &mut kvm_lapic_state, offset: usize, value: u32) {
    for (register, byte) in lapic.regs[offset..offset + 4]
        .iter_mut()
        .zip(value.to_le_bytes())
    {
        *register = byte as i8;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TimerObligation {
    Disarmed,
    Count(std::num::NonZeroU32),
    Periodic(std::num::NonZeroU32),
    Deadline(std::num::NonZeroU64),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LapicTimer {
    lvt: u32,
    initial: u32,
    divide: u32,
    obligation: TimerObligation,
}

impl LapicTimer {
    pub(crate) fn from_record(record: &VcpuRecord) -> Result<Self> {
        let lvt = lapic_read(&record.lapic, APIC_LVTT);
        let initial = lapic_read(&record.lapic, APIC_TMICT);
        let current = lapic_read(&record.lapic, APIC_TMCCT);
        let obligation = match (lvt >> 17) & 3 {
            0 if initial == 0 => TimerObligation::Disarmed,
            0 => TimerObligation::Count(std::num::NonZeroU32::new(current).context(
                "ambiguous LAPIC count one-shot: initial count is nonzero but current count is zero; KVM cannot distinguish completed delivery from an unexported pending IRQ",
            )?),
            1 => std::num::NonZeroU32::new(initial)
                .map_or(TimerObligation::Disarmed, TimerObligation::Periodic),
            2 => {
                let deadline = record.msr(MSR_TSC_DEADLINE)?;
                if deadline == 0 {
                    TimerObligation::Disarmed
                } else {
                    let remaining = deadline.saturating_sub(record.msr(MSR_TSC)?).max(1);
                    TimerObligation::Deadline(std::num::NonZeroU64::new(remaining).unwrap())
                }
            }
            _ => anyhow::bail!("unsupported LAPIC timer mode"),
        };
        Ok(Self {
            lvt,
            initial,
            divide: lapic_read(&record.lapic, APIC_TDCR),
            obligation,
        })
    }

    fn apply_lapic(&self, lapic: &mut kvm_lapic_state) {
        lapic_write(lapic, APIC_LVTT, self.lvt);
        lapic_write(lapic, APIC_TDCR, self.divide);
        lapic_write(lapic, APIC_TMICT, self.initial);
        let current = match self.obligation {
            TimerObligation::Count(count) | TimerObligation::Periodic(count) => count.get(),
            _ => 0,
        };
        lapic_write(lapic, APIC_TMCCT, current);
    }

    pub(crate) fn overlay(&self, record: &mut VcpuRecord) -> Result<()> {
        self.apply_lapic(&mut record.lapic);
        let deadline = match self.obligation {
            TimerObligation::Deadline(remaining) => record
                .msr(MSR_TSC)?
                .checked_add(remaining.get())
                .context("TSC deadline overflow")?,
            _ => 0,
        };
        if let Some(entry) = record
            .msrs
            .iter_mut()
            .find(|entry| entry.index == MSR_TSC_DEADLINE)
        {
            entry.data = deadline;
        }
        Ok(())
    }

    fn arm(&self, fd: &VcpuFd) -> Result<()> {
        let mut lapic = fd.get_lapic()?;
        self.apply_lapic(&mut lapic);
        fd.set_lapic(&lapic)?;
        if let TimerObligation::Deadline(remaining) = self.obligation {
            let mut tsc = Msrs::from_entries(&[kvm_msr_entry {
                index: MSR_TSC,
                ..Default::default()
            }])?;
            ensure!(fd.get_msrs(&mut tsc)? == 1, "incomplete timer KVM_GET_MSRS");
            let deadline = tsc.as_slice()[0]
                .data
                .checked_add(remaining.get())
                .context("TSC deadline overflow")?;
            ensure!(
                fd.set_msrs(&Msrs::from_entries(&[kvm_msr_entry {
                    index: MSR_TSC_DEADLINE,
                    data: deadline,
                    ..Default::default()
                }])?)?
                    == 1,
                "incomplete timer KVM_SET_MSRS"
            );
        }
        Ok(())
    }
}

fn xsave_buffer(bytes: usize) -> Result<Xsave> {
    let base = std::mem::size_of::<kvm_xsave>();
    ensure!(
        bytes >= base && bytes.is_multiple_of(4),
        "invalid XSAVE size"
    );
    Ok(Xsave::new((bytes - base) / 4)?)
}

impl VcpuRecord {
    fn capture(id: VcpuId, fd: &VcpuFd, caps: &StateCapabilities) -> Result<Self> {
        let mut xsave = xsave_buffer(caps.xsave_bytes)?;
        if caps.xsave2 {
            // SAFETY: allocated from KVM_CAP_XSAVE2. Dynamic XSTATE enabling is
            // not performed by this process after capabilities are discovered.
            unsafe {
                fd.get_xsave2(&mut xsave)?;
            }
        } else {
            unsafe {
                xsave.as_mut_fam_struct().xsave = fd.get_xsave()?;
            }
        }
        let mut words = xsave.as_fam_struct_ref().xsave.region.to_vec();
        words.extend_from_slice(xsave.as_slice());
        let mut msrs = Vec::new();
        for indices in caps.msr_indices.chunks(256) {
            let entries: Vec<_> = indices
                .iter()
                .map(|index| kvm_msr_entry {
                    index: *index,
                    ..Default::default()
                })
                .collect();
            let mut batch = Msrs::from_entries(&entries)?;
            ensure!(
                fd.get_msrs(&mut batch)? == entries.len(),
                "incomplete KVM_GET_MSRS"
            );
            msrs.extend_from_slice(batch.as_slice());
        }
        Ok(Self {
            id,
            cpuid: fd.get_cpuid2(KVM_MAX_CPUID_ENTRIES)?.as_slice().to_vec(),
            regs: fd.get_regs()?,
            sregs: fd.get_sregs()?,
            fpu: fd.get_fpu()?.into(),
            xsave: words,
            xcrs: if caps.xcrs {
                Some(fd.get_xcrs()?)
            } else {
                None
            },
            msrs,
            lapic: fd.get_lapic()?,
            mp: fd.get_mp_state()?,
            events: fd.get_vcpu_events()?,
            debug: fd.get_debug_regs()?,
            tsc_khz: fd.get_tsc_khz()?,
        })
    }

    pub fn validate(&self, caps: &StateCapabilities) -> Result<()> {
        ensure!(
            self.id.0 < crate::acpi::MAX_VCPUS,
            "unsupported snapshot APIC id"
        );
        ensure!(
            !self.cpuid.is_empty() && self.cpuid.len() <= KVM_MAX_CPUID_ENTRIES,
            "invalid CPUID count"
        );
        ensure!(
            self.xsave.len().checked_mul(4) == Some(caps.xsave_bytes),
            "incompatible XSAVE size"
        );
        ensure!(
            self.xcrs.is_some() == caps.xcrs,
            "incompatible XCRS capability"
        );
        ensure!(
            self.msrs.len() == caps.msr_indices.len(),
            "incomplete MSR record"
        );
        for (entry, index) in self.msrs.iter().zip(&caps.msr_indices) {
            ensure!(entry.index == *index, "incompatible MSR index list");
        }
        ensure!(self.tsc_khz > 0, "invalid TSC frequency");
        Ok(())
    }

    fn msr(&self, index: u32) -> Result<u64> {
        self.msrs
            .iter()
            .find(|entry| entry.index == index)
            .map(|entry| entry.data)
            .with_context(|| format!("missing timer MSR {index:#x}"))
    }

    pub(crate) fn restore(&self, fd: &VcpuFd, caps: &StateCapabilities) -> Result<LapicTimer> {
        self.validate(caps)?;
        let timer = LapicTimer::from_record(self)?;
        fd.set_cpuid2(&CpuId::from_entries(&self.cpuid)?)?;
        if caps.tsc_control {
            fd.set_tsc_khz(self.tsc_khz)?;
        } else {
            ensure!(
                fd.get_tsc_khz()? == self.tsc_khz,
                "incompatible TSC frequency"
            );
        }
        fd.set_regs(&self.regs)?;
        fd.set_sregs(&self.sregs)?;
        fd.set_fpu(&(&self.fpu).into())?;
        let mut xsave = xsave_buffer(caps.xsave_bytes)?;
        let base = std::mem::size_of::<kvm_xsave>() / 4;
        unsafe {
            xsave
                .as_mut_fam_struct()
                .xsave
                .region
                .copy_from_slice(&self.xsave[..base]);
        }
        xsave.as_mut_slice().copy_from_slice(&self.xsave[base..]);
        // SAFETY: validation matched the full host XSAVE buffer length.
        unsafe {
            fd.set_xsave2(&xsave)?;
        }
        if let Some(xcrs) = &self.xcrs {
            fd.set_xcrs(xcrs)?;
        }
        fd.set_debug_regs(&self.debug)?;
        let mut stopped_lapic = self.lapic;
        lapic_write(&mut stopped_lapic, APIC_TMICT, 0);
        lapic_write(&mut stopped_lapic, APIC_TMCCT, 0);
        fd.set_lapic(&stopped_lapic)?;
        for entries in self.msrs.chunks(256) {
            let stopped: Vec<_> = entries
                .iter()
                .map(|entry| kvm_msr_entry {
                    data: if entry.index == MSR_TSC_DEADLINE {
                        0
                    } else {
                        entry.data
                    },
                    ..*entry
                })
                .collect();
            ensure!(
                fd.set_msrs(&Msrs::from_entries(&stopped)?)? == entries.len(),
                "incomplete KVM_SET_MSRS"
            );
        }
        fd.set_mp_state(self.mp)?;
        fd.set_vcpu_events(&self.events)?;
        Ok(timer)
    }
}

impl VcpuHandle {
    pub fn spawn(
        id: VcpuId,
        mut fd: VcpuFd,
        caps: StateCapabilities,
        reports: UnboundedSender<(VcpuId, VcpuReport)>,
        mut io: impl for<'a> FnMut(IoExit<'a>) -> Result<Option<GuestExitEvent>> + Send + 'static,
    ) -> Result<Self> {
        install_handler()?;
        let shared = Arc::new(Shared {
            control: Mutex::new(Control {
                mode: Mode::Park,
                epoch: 0,
                inspect: VecDeque::new(),
                tid: None,
            }),
            wake: Condvar::new(),
        });
        let worker_shared = shared.clone();
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let thread = thread::Builder::new()
            .name(format!("vcpu-{}", id.0))
            .spawn(move || {
                let initialized = (|| -> Result<()> {
                    signal_mask(libc::SIG_BLOCK)?;
                    let ptr =
                        std::ptr::addr_of_mut!(fd.get_kvm_run().immediate_exit).cast::<AtomicU8>();
                    KICK_BYTE.with(|byte| byte.set(ptr));
                    signal_mask(libc::SIG_UNBLOCK)?;
                    worker_shared
                        .control
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .tid = Some(unsafe { libc::pthread_self() } as usize);
                    Ok(())
                })();
                let ready = initialized.is_ok();
                let _ = ready_tx.send(initialized);
                if ready {
                    loop {
                        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            worker(id, &mut fd, &caps, &worker_shared, &reports, &mut io)
                        }));
                        if result.is_ok() {
                            break;
                        }
                        // The outer scope still owns the fd and IO closure. Reenter
                        // only the faulted wait loop, never guest execution or KVM
                        // inspection after a panic has invalidated the scene.
                        worker_shared.freeze(Mode::Faulted(InspectionState::Panicked));
                        let _ = reports.send((id, VcpuReport::Fault(VcpuFault::ThreadGone)));
                    }
                }
                let requests = {
                    let mut control = worker_shared
                        .control
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    control.mode = Mode::Exit;
                    control.tid = None;
                    std::mem::take(&mut control.inspect)
                };
                for request in requests {
                    request.reject("vCPU exited before inspection");
                }
                let _ = signal_mask(libc::SIG_BLOCK);
                KICK_BYTE.with(|byte| byte.set(std::ptr::null()));
                drop(fd);
                drop(io);
                let _ = reports.send((id, VcpuReport::Exited));
            })
            .context("spawn vCPU worker")?;
        match ready_rx.recv().context("vCPU initialization channel") {
            Ok(Ok(())) => Ok(Self {
                thread: Some(thread),
                shared,
            }),
            error => {
                let _ = thread.join();
                match error {
                    Ok(Err(error)) | Err(error) => Err(error),
                    _ => unreachable!(),
                }
            }
        }
    }

    pub fn run(&self) {
        self.shared.set_mode(Mode::Run);
    }
    pub fn park(&self) {
        self.shared.set_mode(Mode::Park);
    }
    pub fn exit(&self) {
        self.shared.set_mode(Mode::Exit);
    }

    pub(crate) fn stop_handle(&self) -> VcpuStopHandle {
        VcpuStopHandle {
            shared: self.shared.clone(),
        }
    }

    /// A scheduling hint for the reclaimer, not a proof that join succeeded.
    pub(crate) fn is_finished(&self) -> bool {
        self.thread.as_ref().is_none_or(JoinHandle::is_finished)
    }

    /// Blocking reclamation for a shell task, never the VMM event loop.
    pub(crate) fn join(mut self) -> Result<()> {
        self.exit();
        let thread = self.thread.take().context("vCPU worker already joined")?;
        thread
            .join()
            .map_err(|_| anyhow!("vCPU worker panicked during reclamation"))
    }

    /// Blocking state inspection for a shell task. A frozen worker may return
    /// diagnostic state, but never reports Parked or grants a resumable proof.
    pub fn record(&self) -> Result<VcpuRecord> {
        let (tx, rx) = mpsc::channel();
        let mut control = self
            .shared
            .control
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        ensure!(
            matches!(
                control.mode,
                Mode::Park | Mode::Frozen(_) | Mode::Faulted(_)
            ),
            "vCPU inspection requires a parked or frozen worker"
        );
        control.inspect.push_back(Inspection::Record(tx));
        drop(control);
        self.shared.wake.notify_one();
        rx.recv().context("vCPU state reply disconnected")?
    }

    pub(crate) fn wait_parked(&self) -> Result<()> {
        let (tx, rx) = mpsc::channel();
        let mut control = self
            .shared
            .control
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if control.mode == Mode::Exit {
            return Err(ParkInterrupted.into());
        }
        ensure!(
            control.mode == Mode::Park && control.tid.is_some(),
            "vCPU cannot confirm ordinary parking"
        );
        control.inspect.push_back(Inspection::ConfirmParked(tx));
        drop(control);
        self.shared.wake.notify_one();
        rx.recv().context("vCPU park confirmation disconnected")?
    }

    /// Blocking timer preparation for a shell task; frozen workers reject it.
    pub(crate) fn arm_timer(&self, timer: LapicTimer) -> Result<()> {
        let (tx, rx) = mpsc::channel();
        let mut control = self
            .shared
            .control
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        ensure!(
            control.mode == Mode::Park,
            "timer restart requires a parked worker"
        );
        control.inspect.push_back(Inspection::ArmTimer(timer, tx));
        drop(control);
        self.shared.wake.notify_one();
        rx.recv().context("vCPU timer reply disconnected")?
    }
}
impl Drop for VcpuHandle {
    fn drop(&mut self) {
        self.exit();
        // Dropping JoinHandle detaches, without destroying the worker's owners.
    }
}

fn inspect(id: VcpuId, fd: &VcpuFd, caps: &StateCapabilities, mode: Mode, request: Inspection) {
    match mode {
        Mode::Frozen(InspectionState::IncompleteIo)
        | Mode::Faulted(InspectionState::IncompleteIo) => {
            request.reject("vCPU has incomplete terminal IO; state is not snapshot-safe");
        }
        Mode::Faulted(InspectionState::Panicked) | Mode::Frozen(InspectionState::Panicked) => {
            request.reject("vCPU panicked; state inspection is not trustworthy");
        }
        Mode::Park
        | Mode::Frozen(InspectionState::Ready)
        | Mode::Faulted(InspectionState::Ready) => match request {
            Inspection::Record(reply) => {
                let _ = reply.send(VcpuRecord::capture(id, fd, caps));
            }
            Inspection::ConfirmParked(reply) => {
                let _ = reply.send(if mode == Mode::Park {
                    Ok(())
                } else {
                    Err(anyhow!("terminally frozen vCPU is not resumably parked"))
                });
            }
            Inspection::ArmTimer(timer, reply) => {
                let result = if mode == Mode::Park {
                    timer.arm(fd)
                } else {
                    Err(anyhow!("frozen vCPU cannot restart its timer"))
                };
                let _ = reply.send(result);
            }
        },
        Mode::Run | Mode::Exit => request.reject("vCPU is not available for inspection"),
    }
}

fn worker(
    id: VcpuId,
    fd: &mut VcpuFd,
    caps: &StateCapabilities,
    shared: &Shared,
    reports: &UnboundedSender<(VcpuId, VcpuReport)>,
    io: &mut impl for<'a> FnMut(IoExit<'a>) -> Result<Option<GuestExitEvent>>,
) {
    let mut parked_epoch = 0;
    let mut pending_io = false;
    loop {
        // KVM documents that IO/MMIO exits are completed on the *next* RUN.
        // With immediate_exit=1 it completes the instruction before EINTR,
        // without running another guest instruction. Chained MMIO exits are
        // drained too, before Parked or any state inspection is acknowledged.
        // Use atomic stores for both the mainline and signal-handler writes.
        // A non-atomic clear would race the handler in Rust's memory model.
        KICK_BYTE.with(|byte| unsafe {
            (*byte.get()).store(u8::from(pending_io), Ordering::SeqCst);
        });
        if !pending_io {
            let mut control = shared.control.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                match control.mode {
                    Mode::Exit => return,
                    Mode::Run => break,
                    Mode::Park | Mode::Frozen(_) | Mode::Faulted(_) => {
                        if control.mode == Mode::Park && parked_epoch != control.epoch {
                            parked_epoch = control.epoch;
                            let _ = reports.send((id, VcpuReport::Parked));
                        }
                        if let Some(request) = control.inspect.pop_front() {
                            let mode = control.mode;
                            drop(control);
                            inspect(id, fd, caps, mode, request);
                            control = shared.control.lock().unwrap_or_else(|e| e.into_inner());
                        } else {
                            control = shared.wake.wait(control).unwrap_or_else(|e| e.into_inner());
                        }
                    }
                }
            }
        }
        let run = std::ptr::from_mut(fd.get_kvm_run());
        let result: std::result::Result<Option<GuestExitEvent>, VcpuFault> = match fd.run() {
            Ok(VcpuExit::IoIn(port, data)) => {
                pending_io = true;
                // SAFETY: only the owner reads disjoint IO metadata after KVM_RUN returns.
                let size = unsafe { (*run).__bindgen_anon_1.io.size } as usize;
                'items: {
                    for item in data.chunks_mut(size) {
                        match io(IoExit::PioRead(port, item)) {
                            Ok(None) => {}
                            terminal => break 'items terminal,
                        }
                    }
                    Ok(None)
                }
                .map_err(|_| VcpuFault::UnhandledExit(KVM_EXIT_IO))
            }
            Ok(VcpuExit::IoOut(port, data)) => {
                pending_io = true;
                // SAFETY: only the owner reads disjoint IO metadata after KVM_RUN returns.
                let size = unsafe { (*run).__bindgen_anon_1.io.size } as usize;
                'items: {
                    for item in data.chunks(size) {
                        match io(IoExit::PioWrite(port, item)) {
                            Ok(None) => {}
                            terminal => break 'items terminal,
                        }
                    }
                    Ok(None)
                }
                .map_err(|_| VcpuFault::UnhandledExit(KVM_EXIT_IO))
            }
            Ok(VcpuExit::MmioRead(addr, data)) => {
                pending_io = true;
                io(IoExit::MmioRead(addr, data))
                    .map_err(|_| VcpuFault::UnhandledExit(KVM_EXIT_MMIO))
            }
            Ok(VcpuExit::MmioWrite(addr, data)) => {
                pending_io = true;
                io(IoExit::MmioWrite(addr, data))
                    .map_err(|_| VcpuFault::UnhandledExit(KVM_EXIT_MMIO))
            }
            Ok(VcpuExit::Intr | VcpuExit::IrqWindowOpen | VcpuExit::Hlt) => {
                pending_io = false;
                Ok(None)
            }
            Ok(VcpuExit::Shutdown) => Ok(Some(GuestExitEvent::Reset)),
            Ok(VcpuExit::SystemEvent(kind, _)) => Ok(Some(match kind {
                KVM_SYSTEM_EVENT_SHUTDOWN => GuestExitEvent::PowerOff,
                KVM_SYSTEM_EVENT_RESET => GuestExitEvent::Reset,
                _ => GuestExitEvent::Crash,
            })),
            Ok(VcpuExit::FailEntry(reason, _)) => Err(VcpuFault::FailEntry(reason)),
            Ok(VcpuExit::InternalError) => {
                let suberror = unsafe { fd.get_kvm_run().__bindgen_anon_1.internal.suberror };
                Err(VcpuFault::InternalError(suberror))
            }
            Ok(_) => {
                let reason = fd.get_kvm_run().exit_reason;
                Err(VcpuFault::UnhandledExit(reason))
            }
            Err(error) if error.errno() == libc::EINTR => {
                pending_io = false;
                Ok(None)
            }
            Err(error) if error.errno() == libc::EAGAIN => Ok(None),
            Err(error) => Err(VcpuFault::RunErrno(error.errno())),
        };
        let inspection = if pending_io {
            InspectionState::IncompleteIo
        } else {
            InspectionState::Ready
        };
        let (mode, report) = match result {
            Ok(None) => continue,
            Ok(Some(event)) => (Mode::Frozen(inspection), VcpuReport::Event(event)),
            Err(fault) => (Mode::Faulted(inspection), VcpuReport::Fault(fault)),
        };
        // KVM_RUN has returned, but a terminal IO instruction may be incomplete.
        // Preserve its fd without another RUN, and reject snapshot inspection
        // rather than presenting that scene as a successfully parked snapshot.
        shared.freeze(mode);
        pending_io = false;
        let _ = reports.send((id, report));
        // Neither park nor run can overwrite a terminal mode. Only explicit
        // exit releases the fd; the controller decides hold versus reclamation.
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::atomic::AtomicUsize;
    use std::time::{Duration, Instant};

    use vm_memory::{Bytes, GuestAddress, GuestMemoryBackend, GuestMemoryRegion};

    use super::*;

    pub(crate) struct TimerGuest {
        pub(crate) vm: kvm_ioctls::VmFd,
        pub(crate) fd: VcpuFd,
        pub(crate) caps: StateCapabilities,
        pub(crate) memory: vm_memory::GuestMemoryMmap<()>,
    }

    impl TimerGuest {
        pub(crate) fn new() -> Result<Self> {
            Self::with_kernel_pit(true)
        }

        pub(crate) fn without_kernel_pit() -> Result<Self> {
            Self::with_kernel_pit(false)
        }

        fn with_kernel_pit(kernel_pit: bool) -> Result<Self> {
            let kvm = Kvm::new()?;
            let vm = if kernel_pit {
                let vm = kvm.create_vm()?;
                vm.create_irq_chip()?;
                vm.create_pit2(kvm_pit_config::default())?;
                vm
            } else {
                let ctx = crate::ProcessContext {
                    id: "pit-test".into(),
                    version: "test".into(),
                    kvm_ctx: crate::KvmContext { fd: Kvm::new()? },
                    update_logger: |_| Ok(()),
                };
                crate::lifecycle::create_vm(&ctx)?
            };
            let memory =
                vm_memory::GuestMemoryMmap::<()>::from_ranges(&[(GuestAddress(0), 0x20000)])?;
            let region = memory.iter().next().unwrap();
            unsafe {
                vm.set_user_memory_region(kvm_userspace_memory_region {
                    slot: 0,
                    guest_phys_addr: 0,
                    memory_size: region.len(),
                    userspace_addr: region.as_ptr() as u64,
                    flags: 0,
                })?;
            }
            memory.write_slice(&[0xfb, 0x90, 0xe6, 0x80, 0xeb, 0xfb], GuestAddress(0))?;
            memory.write_obj(0x00cf_9b00_0000_ffffu64, GuestAddress(0x3008))?;
            memory.write_obj(0x00cf_9300_0000_ffffu64, GuestAddress(0x3010))?;
            for vector in 0x40u32..=0x42 {
                let handler = 0x4000 + (vector - 0x40) * 0x100;
                let counter = 0x1000 + (vector - 0x40) * 4;
                let gate = u64::from(handler & 0xffff) | (8 << 16) | (0x8e << 40);
                memory.write_obj(gate, GuestAddress(0x2000 + u64::from(vector) * 8))?;
                let mut code = vec![0xff, 0x05];
                code.extend_from_slice(&counter.to_le_bytes());
                code.extend_from_slice(&[
                    0xe6, 0x81, 0xc7, 0x05, 0xb0, 0x00, 0xe0, 0xfe, 0, 0, 0, 0, 0xcf,
                ]);
                memory.write_slice(&code, GuestAddress(u64::from(handler)))?;
            }
            let fd = vm.create_vcpu(0)?;
            fd.set_cpuid2(&kvm.get_supported_cpuid(KVM_MAX_CPUID_ENTRIES)?)?;
            let mut sregs = fd.get_sregs()?;
            sregs.cr0 = 1;
            sregs.cs = kvm_segment {
                base: 0,
                limit: u32::MAX,
                selector: 8,
                type_: 11,
                present: 1,
                s: 1,
                db: 1,
                g: 1,
                ..Default::default()
            };
            let data = kvm_segment {
                type_: 3,
                selector: 16,
                ..sregs.cs
            };
            sregs.ds = data;
            sregs.es = data;
            sregs.ss = data;
            sregs.gdt = kvm_dtable {
                base: 0x3000,
                limit: 23,
                ..Default::default()
            };
            sregs.idt = kvm_dtable {
                base: 0x2000,
                limit: 0x7ff,
                ..Default::default()
            };
            fd.set_sregs(&sregs)?;
            fd.set_regs(&kvm_regs {
                rflags: 2,
                rsp: 0x1f000,
                ..Default::default()
            })?;
            let mut lapic = fd.get_lapic()?;
            lapic_write(&mut lapic, 0xf0, 0x1ff);
            lapic_write(&mut lapic, 0x350, 1 << 16);
            lapic_write(&mut lapic, APIC_LVTT, 0x40);
            lapic_write(&mut lapic, APIC_TDCR, 0xb);
            lapic_write(&mut lapic, APIC_TMICT, 0);
            lapic_write(&mut lapic, APIC_TMCCT, 0);
            fd.set_lapic(&lapic)?;
            for chip_id in [KVM_IRQCHIP_PIC_MASTER, KVM_IRQCHIP_PIC_SLAVE] {
                let mut chip = kvm_irqchip {
                    chip_id,
                    ..Default::default()
                };
                vm.get_irqchip(&mut chip)?;
                chip.chip.pic.imr = 0xff;
                vm.set_irqchip(&chip)?;
            }
            Ok(Self {
                vm,
                fd,
                caps: StateCapabilities::discover(&kvm)?,
                memory,
            })
        }

        pub(crate) fn record(&self) -> Result<VcpuRecord> {
            VcpuRecord::capture(VcpuId(0), &self.fd, &self.caps)
        }

        pub(crate) fn count(&self, vector: u32) -> Result<u32> {
            Ok(self
                .memory
                .read_obj(GuestAddress(0x1000 + u64::from(vector - 0x40) * 4))?)
        }

        pub(crate) fn step(&mut self) -> Result<u16> {
            let port = match self.fd.run()? {
                VcpuExit::IoOut(port, _) => port,
                other => return Err(anyhow!("unexpected timer guest exit: {other:?}")),
            };
            self.fd.set_kvm_immediate_exit(1);
            let result = self.fd.run();
            ensure!(
                matches!(result, Err(error) if error.errno() == libc::EINTR),
                "timer IO did not drain"
            );
            self.fd.set_kvm_immediate_exit(0);
            Ok(port)
        }

        pub(crate) fn run_until(&mut self, vector: u32, count: u32) -> Result<()> {
            let until = Instant::now() + Duration::from_secs(2);
            while self.count(vector)? < count && Instant::now() < until {
                self.step()?;
            }
            ensure!(
                self.count(vector)? == count,
                "timer IRQ delivery timed out or duplicated"
            );
            Ok(())
        }

        fn run_for(&mut self, duration: Duration) -> Result<()> {
            let until = Instant::now() + duration;
            while Instant::now() < until {
                self.step()?;
            }
            Ok(())
        }

        pub(crate) fn copy_ram(&self, destination: &Self) -> Result<()> {
            let mut ram = vec![0; 0x20000];
            self.memory.read_slice(&mut ram, GuestAddress(0))?;
            destination.memory.write_slice(&ram, GuestAddress(0))?;
            Ok(())
        }

        fn set_count_timer(&self, periodic: bool, count: u32) -> Result<()> {
            let mut lapic = self.fd.get_lapic()?;
            lapic_write(
                &mut lapic,
                APIC_LVTT,
                0x40 | if periodic { 1 << 17 } else { 0 },
            );
            lapic_write(&mut lapic, APIC_TMICT, count);
            lapic_write(&mut lapic, APIC_TMCCT, count);
            self.fd.set_lapic(&lapic)?;
            Ok(())
        }
    }

    fn timer_record(mode: u32, initial: u32, current: u32, tsc: u64, deadline: u64) -> VcpuRecord {
        let mut record = VcpuRecord {
            id: VcpuId(0),
            cpuid: vec![],
            regs: Default::default(),
            sregs: Default::default(),
            fpu: kvm_fpu::default().into(),
            xsave: vec![],
            xcrs: None,
            msrs: vec![
                kvm_msr_entry {
                    index: MSR_TSC,
                    data: tsc,
                    ..Default::default()
                },
                kvm_msr_entry {
                    index: MSR_TSC_DEADLINE,
                    data: deadline,
                    ..Default::default()
                },
            ],
            lapic: Default::default(),
            mp: Default::default(),
            events: Default::default(),
            debug: Default::default(),
            tsc_khz: 1,
        };
        lapic_write(&mut record.lapic, APIC_LVTT, 0x40 | (mode << 17));
        lapic_write(&mut record.lapic, APIC_TMICT, initial);
        lapic_write(&mut record.lapic, APIC_TMCCT, current);
        record
    }

    #[test]
    fn timer_classification_never_guesses_completed_count_one_shots() {
        for masked in [0, 1 << 16] {
            for pending in [0, 1 << 0] {
                let mut record = timer_record(0, 100, 0, 0, 0);
                lapic_write(&mut record.lapic, APIC_LVTT, masked | 0x40);
                lapic_write(&mut record.lapic, 0x120, pending);
                lapic_write(&mut record.lapic, 0x220, pending);
                assert!(LapicTimer::from_record(&record).is_err());
            }
        }
        for record in [
            timer_record(0, 0, 0, 0, 0),
            timer_record(0, 100, 1, 0, 0),
            timer_record(1, 100, 0, 0, 0),
            timer_record(2, 0, 0, 100, 0),
            timer_record(2, 0, 0, 100, 50),
            timer_record(2, 0, 0, 100, 200),
        ] {
            assert!(LapicTimer::from_record(&record).is_ok());
        }
        assert!(LapicTimer::from_record(&timer_record(3, 0, 0, 0, 0)).is_err());
    }

    #[test]
    fn deferred_timer_rephase_and_overlay_preserve_irq_state_and_obligations() -> Result<()> {
        for (mode, initial, current, deadline) in [
            (0, 100, 50, 0),
            (1, 100, 0, 0),
            (2, 0, 0, 0),
            (2, 0, 0, 50),
            (2, 0, 0, 200),
        ] {
            let mut record = timer_record(mode, initial, current, 100, deadline);
            lapic_write(&mut record.lapic, 0x120, 3);
            lapic_write(&mut record.lapic, 0x220, 5);
            let timer = LapicTimer::from_record(&record)?;
            record.msrs[0].data = 1000;
            timer.overlay(&mut record)?;
            assert_eq!(LapicTimer::from_record(&record)?, timer);
            assert_eq!(lapic_read(&record.lapic, 0x120), 3);
            assert_eq!(lapic_read(&record.lapic, 0x220), 5);
            let encoded = serde_json::to_vec(&record)?;
            let decoded = serde_json::from_slice(&encoded)?;
            assert_eq!(LapicTimer::from_record(&decoded)?, timer);
        }
        Ok(())
    }

    #[test]
    fn kvm_completed_count_one_shot_is_rejected_without_rearming_source() -> Result<()> {
        let mut guest = TimerGuest::new()?;
        guest.set_count_timer(false, 10_000_000)?;
        guest.run_until(0x40, 1)?;
        guest.run_for(Duration::from_millis(20))?;
        let record = guest.record()?;
        assert_eq!(lapic_read(&record.lapic, APIC_TMCCT), 0);
        assert!(LapicTimer::from_record(&record).is_err());
        guest.run_for(Duration::from_millis(30))?;
        assert_eq!(guest.count(0x40)?, 1);
        Ok(())
    }

    #[test]
    fn kvm_positive_count_one_shot_waits_for_resume_and_preserves_visible_irqs() -> Result<()> {
        let source = TimerGuest::new()?;
        source.set_count_timer(false, 200_000_000)?;
        let record = source.record()?;
        assert!(lapic_read(&record.lapic, APIC_TMCCT) > 0);
        let mut restored = TimerGuest::new()?;
        source.copy_ram(&restored)?;
        let timer = record.restore(&restored.fd, &restored.caps)?;
        thread::sleep(Duration::from_millis(250));
        assert_eq!(lapic_read(&restored.fd.get_lapic()?, APIC_TMICT), 0);
        assert_eq!(restored.count(0x40)?, 0);
        let mut lapic = restored.fd.get_lapic()?;
        lapic_write(&mut lapic, 0x220, 1 << 2);
        restored.fd.set_lapic(&lapic)?;
        timer.arm(&restored.fd)?;
        assert_ne!(lapic_read(&restored.fd.get_lapic()?, 0x220) & (1 << 2), 0);
        restored.run_until(0x42, 1)?;
        let in_handler = restored.record()?;
        assert_ne!(lapic_read(&in_handler.lapic, 0x120) & (1 << 2), 0);
        let mut isr_restore = TimerGuest::new()?;
        restored.copy_ram(&isr_restore)?;
        let pending = in_handler.restore(&isr_restore.fd, &isr_restore.caps)?;
        pending.arm(&isr_restore.fd)?;
        assert_ne!(
            lapic_read(&isr_restore.fd.get_lapic()?, 0x120) & (1 << 2),
            0
        );
        isr_restore.run_for(Duration::from_millis(30))?;
        assert_eq!(
            lapic_read(&isr_restore.fd.get_lapic()?, 0x120) & (1 << 2),
            0
        );
        assert_eq!(isr_restore.count(0x42)?, 1);
        restored.run_until(0x40, 1)?;
        restored.run_for(Duration::from_millis(30))?;
        assert_eq!(restored.count(0x40)?, 1);
        Ok(())
    }

    #[test]
    fn kvm_periodic_lapic_rephases_on_resume_and_keeps_delivering_after_eoi() -> Result<()> {
        let source = TimerGuest::new()?;
        source.set_count_timer(true, 30_000_000)?;
        let record = source.record()?;
        let mut restored = TimerGuest::new()?;
        source.copy_ram(&restored)?;
        let timer = record.restore(&restored.fd, &restored.caps)?;
        thread::sleep(Duration::from_millis(80));
        assert_eq!(lapic_read(&restored.fd.get_lapic()?, 0x220) & 1, 0);
        assert_eq!(lapic_read(&restored.fd.get_lapic()?, APIC_TMICT), 0);
        timer.arm(&restored.fd)?;
        restored.run_until(0x40, 1)?;
        restored.run_until(0x40, 2)?;
        restored.run_until(0x40, 3)?;
        Ok(())
    }

    #[test]
    fn kvm_deadline_overdue_obligation_delivers_once_and_zero_stays_disarmed() -> Result<()> {
        let source = TimerGuest::new()?;
        let supported = source.fd.get_cpuid2(KVM_MAX_CPUID_ENTRIES)?;
        ensure!(
            supported
                .as_slice()
                .iter()
                .any(|entry| entry.function == 1 && entry.ecx & (1 << 24) != 0),
            "KVM host lacks TSC deadline regression support"
        );
        let mut lapic = source.fd.get_lapic()?;
        lapic_write(&mut lapic, APIC_LVTT, 0x40 | (2 << 17));
        source.fd.set_lapic(&lapic)?;
        let tsc = source.record()?.msr(MSR_TSC)?;
        ensure!(
            source.fd.set_msrs(&Msrs::from_entries(&[kvm_msr_entry {
                index: MSR_TSC_DEADLINE,
                data: tsc + u64::from(source.fd.get_tsc_khz()?) * 20,
                ..Default::default()
            }])?)?
                == 1,
            "deadline setup failed"
        );
        thread::sleep(Duration::from_millis(30));
        let record = source.record()?;
        assert!(record.msr(MSR_TSC_DEADLINE)? > 0);
        assert!(record.msr(MSR_TSC_DEADLINE)? <= record.msr(MSR_TSC)?);
        let mut restored = TimerGuest::new()?;
        source.copy_ram(&restored)?;
        let timer = record.restore(&restored.fd, &restored.caps)?;
        thread::sleep(Duration::from_millis(40));
        assert_eq!(restored.record()?.msr(MSR_TSC_DEADLINE)?, 0);
        timer.arm(&restored.fd)?;
        restored.run_until(0x40, 1)?;
        restored.run_for(Duration::from_millis(20))?;
        assert_eq!(restored.count(0x40)?, 1);
        let completed = restored.record()?;
        assert_eq!(completed.msr(MSR_TSC_DEADLINE)?, 0);
        let mut disarmed = TimerGuest::new()?;
        restored.copy_ram(&disarmed)?;
        completed
            .restore(&disarmed.fd, &disarmed.caps)?
            .arm(&disarmed.fd)?;
        disarmed.run_for(Duration::from_millis(30))?;
        assert_eq!(disarmed.count(0x40)?, 1);
        Ok(())
    }

    #[test]
    fn snapshot_apic_id_respects_platform_range() {
        let caps = StateCapabilities {
            msr_indices: Vec::new(),
            xsave_bytes: std::mem::size_of::<kvm_xsave>(),
            xsave2: false,
            xcrs: false,
            tsc_control: false,
        };
        let mut record = VcpuRecord {
            id: VcpuId(0),
            cpuid: vec![kvm_cpuid_entry2::default()],
            regs: kvm_regs::default(),
            sregs: kvm_sregs::default(),
            fpu: kvm_fpu::default().into(),
            xsave: vec![0; caps.xsave_bytes / 4],
            xcrs: None,
            msrs: Vec::new(),
            lapic: kvm_lapic_state::default(),
            mp: kvm_mp_state::default(),
            events: kvm_vcpu_events::default(),
            debug: kvm_debugregs::default(),
            tsc_khz: 1,
        };
        for id in [0, 3, crate::acpi::MAX_VCPUS - 1] {
            record.id = VcpuId(id);
            assert!(record.validate(&caps).is_ok());
        }
        for id in [crate::acpi::MAX_VCPUS, crate::acpi::MAX_VCPUS + 1, u32::MAX] {
            record.id = VcpuId(id);
            assert!(record.validate(&caps).is_err());
        }
    }

    #[test]
    fn kvm_kick_drains_io_and_snapshot_roundtrip() -> Result<()> {
        let kvm = match Kvm::new() {
            Ok(kvm) => kvm,
            Err(error) if [libc::ENOENT, libc::EACCES, libc::ENODEV].contains(&error.errno()) => {
                eprintln!("KVM smoke unavailable: {error}");
                return Ok(());
            }
            Err(error) => return Err(error.into()),
        };
        let caps = StateCapabilities::discover(&kvm)?;
        let vm = kvm.create_vm()?;
        vm.create_irq_chip()?;
        vm.create_pit2(kvm_pit_config::default())?;
        let memory = vm_memory::GuestMemoryMmap::<()>::from_ranges(&[(
            vm_memory::GuestAddress(0),
            0x20000,
        )])?;
        use vm_memory::{Bytes, GuestMemoryBackend, GuestMemoryRegion};
        let region = memory.iter().next().unwrap();
        unsafe {
            vm.set_user_memory_region(kvm_userspace_memory_region {
                slot: 0,
                guest_phys_addr: 0,
                memory_size: region.len(),
                userspace_addr: region.as_ptr() as u64,
                flags: 0,
            })?;
        }
        // A synthetic 32-bit PVH-entry-like guest: increment RAM, OUT, repeat.
        // It exercises pending IO completion and an indefinitely running CPU.
        memory.write_slice(
            &[0xff, 0x05, 0x00, 0x10, 0x00, 0x00, 0xe6, 0x80, 0xeb, 0xf6],
            vm_memory::GuestAddress(0),
        )?;
        let fd = vm.create_vcpu(0)?;
        fd.set_cpuid2(&kvm.get_supported_cpuid(KVM_MAX_CPUID_ENTRIES)?)?;
        let mut sregs = fd.get_sregs()?;
        sregs.cr0 = 1;
        sregs.cs = kvm_segment {
            base: 0,
            limit: u32::MAX,
            selector: 8,
            type_: 11,
            present: 1,
            s: 1,
            db: 1,
            g: 1,
            ..Default::default()
        };
        let data = kvm_segment {
            type_: 3,
            selector: 16,
            ..sregs.cs
        };
        sregs.ds = data;
        sregs.es = data;
        sregs.ss = data;
        fd.set_sregs(&sregs)?;
        fd.set_regs(&kvm_regs {
            rflags: 2,
            ..Default::default()
        })?;
        let (reports, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let count = Arc::new(AtomicUsize::new(0));
        let count_worker = count.clone();
        let capture_at = Arc::new(AtomicUsize::new(usize::MAX));
        let capture_worker = capture_at.clone();
        let (io_ready, io_waiter) = mpsc::sync_channel(1);
        let (release, released) = mpsc::sync_channel(1);
        let worker_memory = memory.clone();
        let handle = VcpuHandle::spawn(VcpuId(0), fd, caps.clone(), reports, move |_| {
            let _memory = &worker_memory;
            let count = count_worker.fetch_add(1, Ordering::SeqCst) + 1;
            if count == capture_worker.load(Ordering::SeqCst) {
                io_ready.send(())?;
                released.recv_timeout(Duration::from_secs(5))?;
            }
            Ok(None)
        })?;
        for _ in 0..32 {
            handle.run();
            // A separate thread can kick immediately; no artificial sleep is
            // needed to widen the race around KVM_RUN entry.
            handle.park();
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            loop {
                match rx.try_recv() {
                    Ok((_, VcpuReport::Parked)) => break,
                    Ok(event) => return Err(anyhow!("unexpected report {event:?}")),
                    Err(tokio::sync::mpsc::error::TryRecvError::Empty)
                        if std::time::Instant::now() < deadline =>
                    {
                        thread::yield_now()
                    }
                    Err(error) => return Err(anyhow!("park timeout/disconnect: {error}")),
                }
            }
        }
        capture_at.store(count.load(Ordering::SeqCst) + 10, Ordering::SeqCst);
        handle.run();
        io_waiter
            .recv_timeout(Duration::from_secs(5))
            .context("guest made no IO progress")?;
        // Pause while userspace is still handling OUT. The worker must finish
        // that instruction through a second RUN before acknowledging Parked.
        handle.park();
        release.send(())?;
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            match rx.try_recv() {
                Ok((_, VcpuReport::Parked)) => break,
                Ok(event) => return Err(anyhow!("unexpected report {event:?}")),
                Err(_) if std::time::Instant::now() < deadline => thread::yield_now(),
                Err(error) => return Err(anyhow!("park timeout: {error}")),
            }
        }
        let record = handle.record()?;
        let encoded = serde_json::to_vec(&record)?;
        let decoded: VcpuRecord = serde_json::from_slice(&encoded)?;
        assert_eq!(record.regs, decoded.regs);
        assert_eq!(
            record.regs.rip, 8,
            "OUT must finish before Parked acknowledgement"
        );
        let ram_count: u32 = memory.read_obj(vm_memory::GuestAddress(0x1000))?;
        assert_eq!(ram_count as usize, count.load(Ordering::SeqCst));
        let mut ram = vec![0; 0x20000];
        memory.read_slice(&mut ram, vm_memory::GuestAddress(0))?;
        let pit = vm.get_pit2()?;
        let clock = vm.get_clock()?;
        let mut chips = Vec::new();
        for chip_id in [
            KVM_IRQCHIP_PIC_MASTER,
            KVM_IRQCHIP_PIC_SLAVE,
            KVM_IRQCHIP_IOAPIC,
        ] {
            let mut chip = kvm_irqchip {
                chip_id,
                ..Default::default()
            };
            vm.get_irqchip(&mut chip)?;
            chips.push(chip);
        }
        handle.join()?;
        drop(vm);
        let restored_vm = kvm.create_vm()?;
        restored_vm.create_irq_chip()?;
        restored_vm.create_pit2(kvm_pit_config::default())?;
        let restored_memory = vm_memory::GuestMemoryMmap::<()>::from_ranges(&[(
            vm_memory::GuestAddress(0),
            ram.len(),
        )])?;
        restored_memory.write_slice(&ram, vm_memory::GuestAddress(0))?;
        let region = restored_memory.iter().next().unwrap();
        unsafe {
            restored_vm.set_user_memory_region(kvm_userspace_memory_region {
                slot: 0,
                guest_phys_addr: 0,
                memory_size: region.len(),
                userspace_addr: region.as_ptr() as u64,
                flags: 0,
            })?;
        }
        for chip in &chips {
            restored_vm.set_irqchip(chip)?;
        }
        restored_vm.set_pit2(&pit)?;
        let restored_fd = restored_vm.create_vcpu(0)?;
        decoded.restore(&restored_fd, &caps)?;
        restored_vm.set_clock(&kvm_clock_data {
            clock: clock.clock,
            ..Default::default()
        })?;
        assert_eq!(restored_fd.get_regs()?, decoded.regs);
        let (reports, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let (io_ready, io_waiter) = mpsc::sync_channel(1);
        let (release, released) = mpsc::sync_channel(1);
        let mut first = true;
        let worker_memory = restored_memory.clone();
        let restored = VcpuHandle::spawn(VcpuId(0), restored_fd, caps, reports, move |_| {
            let _memory = &worker_memory;
            if first {
                first = false;
                io_ready.send(())?;
                released.recv_timeout(Duration::from_secs(5))?;
                Ok(None)
            } else {
                Ok(Some(GuestExitEvent::PowerOff))
            }
        })?;
        restored.run();
        io_waiter.recv_timeout(Duration::from_secs(5))?;
        restored.park();
        release.send(())?;
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            match rx.try_recv() {
                Ok((_, VcpuReport::Parked)) => break,
                Ok(event) => return Err(anyhow!("unexpected restored report {event:?}")),
                Err(_) if std::time::Instant::now() < deadline => thread::yield_now(),
                Err(error) => return Err(anyhow!("restored park timeout: {error}")),
            }
        }
        let restored_count: u32 = restored_memory.read_obj(vm_memory::GuestAddress(0x1000))?;
        assert_eq!(restored_count, ram_count + 1);
        restored.run();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut stopped = false;
        loop {
            match rx.try_recv() {
                Ok((_, VcpuReport::Event(GuestExitEvent::PowerOff))) => {
                    stopped = true;
                    restored.exit();
                }
                Ok((_, VcpuReport::Exited)) => {
                    assert!(stopped);
                    break;
                }
                Ok(event) => return Err(anyhow!("unexpected exit report {event:?}")),
                Err(_) if std::time::Instant::now() < deadline => thread::yield_now(),
                Err(error) => return Err(anyhow!("restored stop timeout: {error}")),
            }
        }
        restored.join()?;
        drop(restored_vm);
        drop(restored_memory);
        Ok(())
    }
}

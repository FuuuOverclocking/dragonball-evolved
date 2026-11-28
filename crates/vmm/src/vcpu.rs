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

use crate::lifecycle::{StopReason, VcpuFault, VcpuId, VcpuReport};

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
enum Mode {
    Park,
    Run,
    Exit,
}

struct Control {
    mode: Mode,
    epoch: u64,
    inspect: VecDeque<mpsc::Sender<Result<VcpuRecord>>>,
}

struct Shared {
    control: Mutex<Control>,
    wake: Condvar,
}

/// A handle never owns or borrows the vCPU fd. Drop requests exit and joins,
/// including partially constructed VM teardown and unwinding of the VMM loop.
pub struct VcpuHandle {
    thread: Option<JoinHandle<()>>,
    // musl pthread_t is a non-Send pointer. This opaque token is never dereferenced;
    // the owned join handle keeps its signal identity valid until joining.
    tid: usize,
    shared: Arc<Shared>,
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

    pub fn restore(&self, fd: &VcpuFd, caps: &StateCapabilities) -> Result<()> {
        self.validate(caps)?;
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
        fd.set_lapic(&self.lapic)?;
        for entries in self.msrs.chunks(256) {
            ensure!(
                fd.set_msrs(&Msrs::from_entries(entries)?)? == entries.len(),
                "incomplete KVM_SET_MSRS"
            );
        }
        fd.set_mp_state(self.mp)?;
        fd.set_vcpu_events(&self.events)?;
        Ok(())
    }
}

impl VcpuHandle {
    pub fn spawn(
        id: VcpuId,
        mut fd: VcpuFd,
        caps: StateCapabilities,
        reports: UnboundedSender<(VcpuId, VcpuReport)>,
        mut io: impl for<'a> FnMut(IoExit<'a>) -> Result<Option<StopReason>> + Send + 'static,
    ) -> Result<Self> {
        install_handler()?;
        let shared = Arc::new(Shared {
            control: Mutex::new(Control {
                mode: Mode::Park,
                epoch: 0,
                inspect: VecDeque::new(),
            }),
            wake: Condvar::new(),
        });
        let worker_shared = shared.clone();
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let thread = thread::Builder::new()
            .name(format!("vcpu-{}", id.0))
            .spawn(move || {
                let initialized = (|| -> Result<usize> {
                    signal_mask(libc::SIG_BLOCK)?;
                    let ptr =
                        std::ptr::addr_of_mut!(fd.get_kvm_run().immediate_exit).cast::<AtomicU8>();
                    KICK_BYTE.with(|byte| byte.set(ptr));
                    signal_mask(libc::SIG_UNBLOCK)?;
                    Ok(unsafe { libc::pthread_self() } as usize)
                })();
                let ready = initialized.is_ok();
                let _ = ready_tx.send(initialized);
                if ready {
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        worker(id, &mut fd, &caps, &worker_shared, &reports, &mut io)
                    }));
                    if result.is_err() {
                        let _ = reports.send((
                            id,
                            VcpuReport::Stop(StopReason::VcpuFault {
                                vcpu: id,
                                fault: VcpuFault::ThreadGone,
                            }),
                        ));
                    }
                }
                {
                    let mut control = worker_shared
                        .control
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    control.mode = Mode::Exit;
                    for reply in control.inspect.drain(..) {
                        let _ = reply.send(Err(anyhow!("vCPU exited before state inspection")));
                    }
                }
                let _ = signal_mask(libc::SIG_BLOCK);
                KICK_BYTE.with(|byte| byte.set(std::ptr::null()));
                drop(fd);
                let _ = reports.send((id, VcpuReport::Exited));
            })
            .context("spawn vCPU worker")?;
        match ready_rx.recv().context("vCPU initialization channel") {
            Ok(Ok(tid)) => Ok(Self {
                thread: Some(thread),
                tid,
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

    fn set_mode(&self, mode: Mode) {
        let mut control = self
            .shared
            .control
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if control.mode == Mode::Exit {
            return;
        }
        control.mode = mode;
        control.epoch = control.epoch.wrapping_add(1);
        drop(control);
        self.shared.wake.notify_one();
        // The handler sets immediate_exit even if the signal arrives *before*
        // KVM_RUN. ESRCH is harmless: the thread reports Exited on return.
        unsafe {
            libc::pthread_kill(self.tid as libc::pthread_t, kick_signal());
        }
    }
    pub fn run(&self) {
        self.set_mode(Mode::Run);
    }
    pub fn park(&self) {
        self.set_mode(Mode::Park);
    }
    pub fn exit(&self) {
        self.set_mode(Mode::Exit);
    }

    pub fn record(&self) -> Result<VcpuRecord> {
        let (tx, rx) = mpsc::channel();
        let mut control = self
            .shared
            .control
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        ensure!(
            control.mode == Mode::Park,
            "vCPU snapshot requires a parked worker"
        );
        control.inspect.push_back(tx);
        drop(control);
        self.shared.wake.notify_one();
        rx.recv().context("vCPU state reply disconnected")?
    }

    pub fn join(mut self) {
        self.exit();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}
impl Drop for VcpuHandle {
    fn drop(&mut self) {
        self.exit();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn worker(
    id: VcpuId,
    fd: &mut VcpuFd,
    caps: &StateCapabilities,
    shared: &Shared,
    reports: &UnboundedSender<(VcpuId, VcpuReport)>,
    io: &mut impl for<'a> FnMut(IoExit<'a>) -> Result<Option<StopReason>>,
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
                    Mode::Park => {
                        if parked_epoch != control.epoch {
                            parked_epoch = control.epoch;
                            let _ = reports.send((id, VcpuReport::Parked));
                        }
                        if let Some(reply) = control.inspect.pop_front() {
                            drop(control);
                            let _ = reply.send(VcpuRecord::capture(id, fd, caps));
                            control = shared.control.lock().unwrap_or_else(|e| e.into_inner());
                        } else {
                            control = shared.wake.wait(control).unwrap_or_else(|e| e.into_inner());
                        }
                    }
                }
            }
        }
        let result = match fd.run() {
            Ok(VcpuExit::IoIn(port, data)) => {
                pending_io = true;
                io(IoExit::PioRead(port, data))
            }
            Ok(VcpuExit::IoOut(port, data)) => {
                pending_io = true;
                io(IoExit::PioWrite(port, data))
            }
            Ok(VcpuExit::MmioRead(addr, data)) => {
                pending_io = true;
                io(IoExit::MmioRead(addr, data))
            }
            Ok(VcpuExit::MmioWrite(addr, data)) => {
                pending_io = true;
                io(IoExit::MmioWrite(addr, data))
            }
            Ok(VcpuExit::Intr | VcpuExit::IrqWindowOpen | VcpuExit::Hlt) => {
                pending_io = false;
                Ok(None)
            }
            Ok(VcpuExit::Shutdown) => Ok(Some(StopReason::GuestReset)),
            Ok(VcpuExit::SystemEvent(kind, _)) => Ok(Some(match kind {
                KVM_SYSTEM_EVENT_SHUTDOWN => StopReason::GuestPowerOff,
                KVM_SYSTEM_EVENT_RESET => StopReason::GuestReset,
                _ => StopReason::GuestCrash,
            })),
            Ok(VcpuExit::FailEntry(reason, _)) => Ok(Some(StopReason::VcpuFault {
                vcpu: id,
                fault: VcpuFault::FailEntry(reason),
            })),
            Ok(VcpuExit::InternalError) => {
                let suberror = unsafe { fd.get_kvm_run().__bindgen_anon_1.internal.suberror };
                Ok(Some(StopReason::VcpuFault {
                    vcpu: id,
                    fault: VcpuFault::InternalError(suberror),
                }))
            }
            Ok(_) => {
                let reason = fd.get_kvm_run().exit_reason;
                Ok(Some(StopReason::VcpuFault {
                    vcpu: id,
                    fault: VcpuFault::UnhandledExit(reason),
                }))
            }
            Err(error) if error.errno() == libc::EINTR => {
                pending_io = false;
                Ok(None)
            }
            Err(error) if error.errno() == libc::EAGAIN => Ok(None),
            Err(error) => Ok(Some(StopReason::VcpuFault {
                vcpu: id,
                fault: VcpuFault::RunErrno(error.errno()),
            })),
        };
        match result {
            Ok(None) => {}
            reason => {
                let reason = reason
                    .unwrap_or(Some(StopReason::VcpuFault {
                        vcpu: id,
                        fault: VcpuFault::UnhandledExit(KVM_EXIT_MMIO),
                    }))
                    .unwrap();
                let _ = reports.send((id, VcpuReport::Stop(reason)));
                // Do not acknowledge a pause after a terminal correctness fault.
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use std::time::Duration;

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
        let handle = VcpuHandle::spawn(VcpuId(0), fd, caps.clone(), reports, move |_| {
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
        handle.join();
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
        let restored = VcpuHandle::spawn(VcpuId(0), restored_fd, caps, reports, move |_| {
            if first {
                first = false;
                io_ready.send(())?;
                released.recv_timeout(Duration::from_secs(5))?;
                Ok(None)
            } else {
                Ok(Some(StopReason::GuestPowerOff))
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
                Ok((_, VcpuReport::Stop(StopReason::GuestPowerOff))) => stopped = true,
                Ok((_, VcpuReport::Exited)) => {
                    assert!(stopped);
                    break;
                }
                Ok(event) => return Err(anyhow!("unexpected exit report {event:?}")),
                Err(_) if std::time::Instant::now() < deadline => thread::yield_now(),
                Err(error) => return Err(anyhow!("restored stop timeout: {error}")),
            }
        }
        restored.join();
        drop(restored_vm);
        drop(restored_memory);
        Ok(())
    }
}

//! Baseline modern virtio PCI devices. Guest state and allocation records are plain data;
//! host files, cloned KVM descriptors, mappings, and worker threads are never serialized.
//! Workers own individual device locks. The immutable bus never locks the whole device set.

mod block;
mod console;
mod pci;
mod pit;
mod pm;
mod queue;
#[cfg(test)]
mod tests;

use std::collections::BTreeSet;
use std::io;
use std::os::fd::{AsRawFd, BorrowedFd, OwnedFd};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use block::Block;
pub use block::BlockRecord;
use console::Console;
pub use console::ConsoleRecord;
use kvm_ioctls::VmFd;
pub use pci::PciRecord;
use pci::{BAR_SIZE, Backend, PciDevice};
pub use pit::PitRecord;
use pit::{Pit, PitWorker};
use pm::Pm;
pub use pm::PmRecord;
use serde::{Deserialize, Serialize};

use crate::lifecycle::VmSpec;
use crate::memory::{AddressMap, MemoryView, WindowKind};

pub const PCI32_START: u64 = 0xc000_0000;
pub const PCI32_END: u64 = 0xe000_0000;
pub const ECAM_START: u64 = 0xe000_0000;
pub const ECAM_SIZE: u64 = 256 << 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Bdf {
    pub segment: u16,
    pub bus: u8,
    pub device: u8,
    pub function: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Gsi(pub u32);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct BarGrant {
    pub base: u64,
    pub size: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum DeviceId {
    Console,
    Block(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Allocation {
    pub id: DeviceId,
    pub bdf: Bdf,
    pub bar: BarGrant,
    pub gsi: Gsi,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlatformRecord {
    pub bridge: Bdf,
    pub ecam: BarGrant,
    pub pci32: BarGrant,
    pub config_address_port: u16,
    pub config_data_port: u16,
    pub pm_event_port: u16,
    pub pm_control_port: u16,
    pub pm_timer_port: u16,
    pub sci_gsi: Gsi,
    pub pit_counter_port: u16,
    pub pit_control_port: u16,
    pub speaker_port: u16,
    pub pit_gsi: Gsi,
    pub keyboard_data_port: u16,
    pub keyboard_command_port: u16,
    // Architectural alias: single-byte CF9 reset shares a byte of the CF8 latch.
    pub reset_port: u16,
}

impl Default for PlatformRecord {
    fn default() -> Self {
        Self {
            bridge: Bdf {
                segment: 0,
                bus: 0,
                device: 0,
                function: 0,
            },
            ecam: BarGrant {
                base: ECAM_START,
                size: ECAM_SIZE,
            },
            pci32: BarGrant {
                base: PCI32_START,
                size: PCI32_END - PCI32_START,
            },
            config_address_port: 0xcf8,
            config_data_port: 0xcfc,
            pm_event_port: 0x600,
            pm_control_port: 0x604,
            pm_timer_port: 0x608,
            sci_gsi: Gsi(9),
            pit_counter_port: 0x40,
            pit_control_port: 0x43,
            speaker_port: 0x61,
            pit_gsi: Gsi(0),
            keyboard_data_port: 0x60,
            keyboard_command_port: 0x64,
            reset_port: 0xcf9,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum BackendRecord {
    Block(BlockRecord),
    Console(ConsoleRecord),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceRecord {
    pub allocation: Allocation,
    pub pci: PciRecord,
    pub backend: BackendRecord,
    pub fault: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum BusEffect {
    Reset,
    PowerOff,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlatformState {
    pub config_address: u32,
    pub reset_control: u8,
    pub pending_effect: Option<BusEffect>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DevicesRecord {
    pub version: u32,
    pub platform: PlatformRecord,
    pub platform_state: PlatformState,
    pub pm: PmRecord,
    pub pit: PitRecord,
    pub devices: Vec<DeviceRecord>,
}

/// Pure first-boot policy. Replay validates these values but never invokes this function.
pub fn plan(spec: &VmSpec) -> Result<Vec<Allocation>> {
    ensure!(
        spec.disks.len() <= 30,
        "single PCI bus supports at most 30 disks plus console"
    );
    let mut ids = vec![DeviceId::Console];
    let mut seen = BTreeSet::new();
    for disk in &spec.disks {
        ensure!(seen.insert(disk.id.clone()), "duplicate disk identifier");
        ids.push(DeviceId::Block(disk.id.clone()));
    }
    Ok(ids
        .into_iter()
        .enumerate()
        .map(|(index, id)| {
            let device = index as u8 + 1;
            Allocation {
                id,
                bdf: Bdf {
                    segment: 0,
                    bus: 0,
                    device,
                    function: 0,
                },
                bar: BarGrant {
                    base: PCI32_START + index as u64 * BAR_SIZE,
                    size: BAR_SIZE,
                },
                gsi: Gsi(16 + u32::from((device - 1) % 4)),
            }
        })
        .collect())
}

fn validate_allocations(allocations: &[Allocation], bars: &[u64]) -> Result<()> {
    ensure!(allocations.len() == bars.len(), "missing BAR state");
    let mut ids = BTreeSet::new();
    let mut bdfs = BTreeSet::new();
    for (index, allocation) in allocations.iter().enumerate() {
        let bdf = allocation.bdf;
        ensure!(
            bdf.segment == 0 && bdf.bus == 0 && (1..=31).contains(&bdf.device) && bdf.function == 0,
            "unsupported BDF"
        );
        ensure!(
            ids.insert(allocation.id.clone()) && bdfs.insert(bdf),
            "duplicate device or BDF"
        );
        ensure!(
            allocation.bar.size == BAR_SIZE
                && valid_bar(allocation.bar.base)
                && valid_bar(bars[index]),
            "invalid PCI BAR grant/state"
        );
        ensure!(
            allocation.gsi.0 == 16 + u32::from((bdf.device - 1) % 4),
            "recorded INTx route does not match platform wiring"
        );
        for (other, previous) in allocations[..index].iter().enumerate() {
            ensure!(
                !overlap(allocation.bar.base, previous.bar.base),
                "overlapping allocation grants"
            );
            ensure!(
                !overlap(bars[index], bars[other]),
                "overlapping mapped BARs"
            );
        }
    }
    Ok(())
}

fn validate_map(map: &AddressMap) -> Result<()> {
    ensure!(
        map.windows().iter().any(|w| w.kind == WindowKind::PciMmio32
            && w.range.start().0 == PCI32_START
            && w.range.end().0 == PCI32_END),
        "missing baseline PCI32 window"
    );
    ensure!(
        map.windows().iter().any(|w| w.kind == WindowKind::PciEcam
            && w.range.start().0 == ECAM_START
            && w.range.len().get() == ECAM_SIZE),
        "missing baseline ECAM window"
    );
    Ok(())
}

fn valid_bar(base: u64) -> bool {
    (PCI32_START..=PCI32_END - BAR_SIZE).contains(&base) && base.is_multiple_of(BAR_SIZE)
}

fn overlap(a: u64, b: u64) -> bool {
    a < b + BAR_SIZE && b < a + BAR_SIZE
}

fn lock<T>(mutex: &Mutex<T>) -> Result<MutexGuard<'_, T>> {
    mutex
        .lock()
        .map_err(|_| anyhow::anyhow!("device synchronization poisoned"))
}

/// Shared INTx wires aggregate source bits: acknowledging one device must not
/// deassert another device on the same GSI. The owned duplicate keeps KVM alive.
struct IrqLines {
    vm: OwnedFd,
    sources: Mutex<[u32; 4]>,
}

impl IrqLines {
    fn new(vm: &VmFd) -> Result<Self> {
        // SAFETY: the borrowed fd cannot outlive vm, and duplication owns a new fd.
        let fd = unsafe { BorrowedFd::borrow_raw(vm.as_raw_fd()) }.try_clone_to_owned()?;
        Ok(Self {
            vm: fd,
            sources: Mutex::new([0; 4]),
        })
    }

    fn update(&self, allocation: &Allocation, active: bool) -> Result<()> {
        let index = (allocation.gsi.0 - 16) as usize;
        let bit = 1u32 << allocation.bdf.device;
        let mut sources = lock(&self.sources)?;
        let old = sources[index];
        let new = if active { old | bit } else { old & !bit };
        if (old != 0) != (new != 0) {
            self.set_line(allocation.gsi.0, new != 0)?;
        }
        sources[index] = new;
        Ok(())
    }

    fn set_line(&self, gsi: u32, active: bool) -> Result<()> {
        let mut level = kvm_bindings::kvm_irq_level::default();
        level.__bindgen_anon_1.irq = gsi;
        level.level = u32::from(active);
        // KVM_IRQ_LINE = _IOW(KVMIO, 0x61, struct kvm_irq_level).
        // SAFETY: vm is an owned duplicate of a VmFd; level has the ABI size.
        let result = unsafe { libc::ioctl(self.vm.as_raw_fd(), 0x4008_ae61 as _, &level) };
        if result < 0 {
            return Err(io::Error::last_os_error().into());
        }
        Ok(())
    }
}

/// Transferred source handles must not deassert target IRQ wires on Drop.
struct IrqCleanup {
    lines: Arc<IrqLines>,
    pit: Gsi,
    sci: Gsi,
}

impl IrqCleanup {
    fn finish(self, report: &mut DeviceStopReport) {
        for gsi in [self.pit.0, self.sci.0, 16, 17, 18, 19] {
            let id = format!("irq:{gsi}");
            report.capture(&id, self.lines.set_line(gsi, false));
            report.complete(id);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RunState {
    Running,
    Paused,
    Stopping,
}

#[repr(u8)]
#[derive(Clone, Copy)]
enum StopRequest {
    Open,
    Freeze,
    Exit,
}

// Condvar notifications without its mutex can race a waiter. Bounded idle waits
// close that race; this bounds observation, NEVER cancellation of admitted I/O.
const CONTROL_POLL: Duration = Duration::from_millis(10);

struct Control {
    state: Mutex<RunState>,
    stop: AtomicU8,
    wake: Condvar,
}

impl Control {
    fn new(state: RunState) -> Self {
        Self {
            state: Mutex::new(state),
            stop: AtomicU8::new(StopRequest::Open as u8),
            wake: Condvar::new(),
        }
    }

    fn request_stop(&self) {
        self.stop.store(StopRequest::Exit as u8, Ordering::Release);
        self.wake.notify_all();
    }

    fn stopping(&self) -> bool {
        self.stop.load(Ordering::Acquire) != StopRequest::Open as u8
    }
}

struct Route {
    device: Arc<Mutex<PciDevice>>,
    control: Arc<Control>,
}

struct Worker {
    id: DeviceId,
    device: Arc<Mutex<PciDevice>>,
    control: Arc<Control>,
    thread: Option<JoinHandle<()>>,
}

impl Worker {
    fn spawn(
        device: Arc<Mutex<PciDevice>>,
        control: Arc<Control>,
        memory: MemoryView,
        irq: Arc<IrqLines>,
    ) -> Result<Self> {
        let id = lock(&device)?.allocation.id.clone();
        let worker_device = device.clone();
        let worker_control = control.clone();
        let thread = thread::Builder::new()
            .name("virtio-worker".into())
            .spawn(move || {
                loop {
                    let Ok(mut state) = worker_control.state.lock() else {
                        break;
                    };
                    while *state == RunState::Paused && !worker_control.stopping() {
                        let Ok((next, _)) = worker_control.wake.wait_timeout(state, CONTROL_POLL)
                        else {
                            return;
                        };
                        state = next;
                    }
                    if *state == RunState::Stopping || worker_control.stopping() {
                        break;
                    }
                    // Acquire the device while still holding admission. pause first closes
                    // admission and then drains this lock, so a late dispatch cannot race it.
                    let Ok(mut device) = worker_device.lock() else {
                        break;
                    };
                    if worker_control.stopping() {
                        break;
                    }
                    drop(state);
                    let view = memory.memory();
                    device.process(&view, &irq);
                    drop(device);
                    let Ok(state) = worker_control.state.lock() else {
                        break;
                    };
                    if *state == RunState::Running && !worker_control.stopping() {
                        // Periodic polling also observes RX input and descriptors posted without
                        // notify. Admitted backend I/O has no cancellation/deadline guarantee.
                        if worker_control
                            .wake
                            .wait_timeout(state, Duration::from_millis(10))
                            .is_err()
                        {
                            break;
                        }
                    }
                }
            })
            .context("spawn virtio device worker")?;
        Ok(Self {
            id,
            device,
            control,
            thread: Some(thread),
        })
    }

    fn close_admission(&self) {
        // A poisoned device/control is not trusted for replay or resume, but its
        // lock can still be drained. Never let one failure leave later workers live.
        *self.control.state.lock().unwrap_or_else(|e| e.into_inner()) = RunState::Paused;
        self.control.wake.notify_all();
    }

    fn drain(&self) {
        drop(self.device.lock().unwrap_or_else(|e| e.into_inner()));
    }

    fn request_stop(&self) {
        self.control.request_stop();
    }

    fn join(&mut self) -> Result<()> {
        if let Some(thread) = self.thread.take() {
            thread
                .join()
                .map_err(|_| anyhow::anyhow!("device worker panicked"))?;
        }
        Ok(())
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        // The actual thread retains device, memory and IRQ fd until it exits.
        // Dropping JoinHandle detaches, but never cancels an admitted operation.
        self.request_stop();
    }
}

/// An identity is completed only when every attempted operation for it succeeded.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct DeviceStopReport {
    pub completed: Vec<String>,
    pub errors: Vec<(String, String)>,
}

impl DeviceStopReport {
    fn fail(&mut self, id: &str, error: impl Into<String>) {
        self.completed.retain(|completed| completed != id);
        self.errors.push((id.into(), error.into()));
    }

    fn capture(&mut self, id: &str, result: Result<()>) {
        if let Err(error) = result {
            self.fail(id, format!("{error:#}"));
        }
    }

    fn complete(&mut self, id: String) {
        if !self.errors.iter().any(|(failed, _)| failed == &id) {
            self.completed.push(id);
        }
    }
}

fn stop_identity(id: &DeviceId) -> String {
    match id {
        DeviceId::Console => "console".into(),
        DeviceId::Block(id) => format!("block:{id}"),
    }
}

/// Cleanup rights move by value so dropping local handles cannot affect the guest.
pub(crate) struct DeviceCleanup {
    irq: IrqCleanup,
    endpoints: Vec<console::EndpointCleanup>,
}

impl DeviceCleanup {
    /// Blocking cleanup: outer task only, after all dispatch owners quiesced.
    pub(crate) fn finish(self) -> DeviceStopReport {
        let mut report = DeviceStopReport::default();
        self.irq.finish(&mut report);
        for endpoint in self.endpoints {
            report.capture("console-endpoint", endpoint.finish().map_err(Into::into));
        }
        report.complete("console-endpoint".into());
        report
    }
}

// Only construction uses this guard. Workers are born paused and no bus has
// escaped, so failed realization can safely clean endpoints and initial wires.
struct RealizationCleanup(Option<DeviceCleanup>);

impl Drop for RealizationCleanup {
    fn drop(&mut self) {
        if let Some(cleanup) = self.0.take() {
            let _ = cleanup.finish();
        }
    }
}

/// Worker closures retain their resources until admitted I/O completes.
pub(crate) struct DeviceLocalHandles {
    pit: PitWorker,
    workers: Vec<Worker>,
    bus: Arc<IoBus>,
}

/// An outer task owns this value during stopping. It is not a cancellation token.
pub(crate) struct DeviceReclaimer {
    handles: DeviceLocalHandles,
    cleanup: DeviceCleanup,
}

impl DeviceReclaimer {
    /// Backend I/O may block indefinitely, so reclamation belongs on an outer task.
    pub(crate) fn finish(self) -> DeviceStopReport {
        let (mut handles, cleanup) = self.into_local_handles();
        let mut report = handles.stop_local_execution();
        // Recover poison for teardown so every backend still gets a flush attempt.
        for worker in &handles.workers {
            let id = stop_identity(&worker.id);
            let device = worker.device.lock().unwrap_or_else(|e| e.into_inner());
            if let Backend::Block(block) = &device.backend {
                report.capture(&id, block.flush().context("flush backend on stop"));
            }
        }
        let _ = handles.close();
        let cleaned = cleanup.finish();
        report.completed.extend(cleaned.completed);
        report.errors.extend(cleaned.errors);
        report
    }

    fn into_local_handles(self) -> (DeviceLocalHandles, DeviceCleanup) {
        (self.handles, self.cleanup)
    }
}

#[derive(Clone)]
pub(crate) struct DeviceStopHandle {
    controls: Vec<Arc<Control>>,
}

impl DeviceStopHandle {
    pub(crate) fn request_stop(&self) {
        for control in &self.controls {
            control.request_stop();
        }
    }

    pub(crate) fn request_freeze(&self) {
        for control in &self.controls {
            control
                .stop
                .fetch_max(StopRequest::Freeze as u8, Ordering::AcqRel);
            control.wake.notify_all();
            if let Ok(mut state) = control.state.try_lock() {
                *state = RunState::Paused;
                control.wake.notify_all();
            }
        }
    }
}

/// A pre-provisioned disposal thread keeps Drop from blocking the runtime.
pub struct Devices {
    owner: Option<DeviceReclaimer>,
    abandoned: mpsc::Sender<DeviceReclaimer>,
    #[cfg(test)]
    pub(crate) flush_failure: Option<DeviceId>,
}

impl Drop for Devices {
    fn drop(&mut self) {
        if let Some(owner) = self.owner.take() {
            owner.handles.request_stop();
            // The receiver only waits for this one value; it cannot exit while
            // this sender is live. Even on disconnect, handle Drop only requests
            // exit and capability Drop never deasserts/unlinks an active owner.
            let _ = self.abandoned.send(owner);
        }
    }
}

impl Devices {
    #[cfg(test)]
    pub fn new(spec: &VmSpec, vm: &VmFd, memory: MemoryView, map: &AddressMap) -> Result<Self> {
        Self::new_with_state(spec, vm, memory, map, RunState::Running)
    }

    pub(crate) fn new_paused(
        spec: &VmSpec,
        vm: &VmFd,
        memory: MemoryView,
        map: &AddressMap,
    ) -> Result<Self> {
        Self::new_with_state(spec, vm, memory, map, RunState::Paused)
    }

    fn new_with_state(
        spec: &VmSpec,
        vm: &VmFd,
        memory: MemoryView,
        map: &AddressMap,
        initial_state: RunState,
    ) -> Result<Self> {
        validate_map(map)?;
        let allocations = plan(spec)?;
        let records: Vec<_> = allocations
            .iter()
            .map(|allocation| {
                PciRecord::new(
                    allocation.bar.base,
                    if allocation.id == DeviceId::Console {
                        2
                    } else {
                        1
                    },
                )
            })
            .collect();
        let now = Instant::now();
        let mut pm = Pm::new(now);
        pm.pause(now);
        let mut pit = Pit::new(now);
        pit.pause(now);
        Self::realize(
            spec,
            vm,
            memory,
            allocations,
            records,
            None,
            PlatformRecord::default(),
            PlatformState::default(),
            pm,
            pit,
            initial_state,
        )
    }

    /// Replay is mechanism only. No call to plan, no relocation, and no backend identity
    /// inferred from vector positions. Restored workers remain paused until resume.
    pub fn restore(
        record: &DevicesRecord,
        spec: &VmSpec,
        vm: &VmFd,
        memory: MemoryView,
        map: &AddressMap,
    ) -> Result<Self> {
        validate_map(map)?;
        ensure!(
            record.version == 4 && record.platform == PlatformRecord::default(),
            "unsupported device snapshot platform/version"
        );
        let allocations = record
            .devices
            .iter()
            .map(|d| d.allocation.clone())
            .collect();
        let states = record.devices.iter().map(|d| d.pci.clone()).collect();
        Self::realize(
            spec,
            vm,
            memory,
            allocations,
            states,
            Some(&record.devices),
            record.platform.clone(),
            record.platform_state.clone(),
            Pm::restore(record.pm.clone())?,
            Pit::restore(record.pit.clone())?,
            RunState::Paused,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn realize(
        spec: &VmSpec,
        vm: &VmFd,
        memory: MemoryView,
        allocations: Vec<Allocation>,
        states: Vec<PciRecord>,
        saved: Option<&[DeviceRecord]>,
        platform: PlatformRecord,
        platform_state: PlatformState,
        mut pm: Pm,
        mut pit: Pit,
        initial_state: RunState,
    ) -> Result<Self> {
        let bars: Vec<_> = states.iter().map(|s| s.bar).collect();
        validate_allocations(&allocations, &bars)?;
        let expected: BTreeSet<_> = std::iter::once(DeviceId::Console)
            .chain(spec.disks.iter().map(|d| DeviceId::Block(d.id.clone())))
            .collect();
        ensure!(
            expected.len() == spec.disks.len() + 1
                && allocations.len() == expected.len()
                && allocations.iter().all(|a| expected.contains(&a.id)),
            "snapshot device identities differ from VM spec"
        );
        let irq = Arc::new(IrqLines::new(vm)?);
        let mut cleanup = RealizationCleanup(Some(DeviceCleanup {
            irq: IrqCleanup {
                lines: irq.clone(),
                pit: platform.pit_gsi,
                sci: platform.sci_gsi,
            },
            endpoints: Vec::new(),
        }));
        let now = Instant::now();
        pm.pause(now);
        pit.pause(now);
        let mut workers = Vec::new();
        let mut routes = Vec::new();
        for (index, (allocation, state)) in allocations.iter().zip(states).enumerate() {
            let old = saved.map(|records| &records[index]);
            let backend = match &allocation.id {
                DeviceId::Console => {
                    let record = match old.map(|d| &d.backend) {
                        Some(BackendRecord::Console(c)) => c.clone(),
                        None => ConsoleRecord::default(),
                        _ => anyhow::bail!("console/backend identity mismatch"),
                    };
                    let mut console = Console::open(&spec.console, record)?;
                    if let Some(endpoint) = console.take_cleanup() {
                        cleanup.0.as_mut().unwrap().endpoints.push(endpoint);
                    }
                    Backend::Console(console)
                }
                DeviceId::Block(id) => {
                    let config = spec
                        .disks
                        .iter()
                        .find(|d| &d.id == id)
                        .context("disk spec missing")?;
                    let record = match old.map(|d| &d.backend) {
                        Some(BackendRecord::Block(b)) => Some(b),
                        None => None,
                        _ => anyhow::bail!("block/backend identity mismatch"),
                    };
                    Backend::Block(Block::open(config, record)?)
                }
            };
            let device = PciDevice {
                allocation: allocation.clone(),
                state,
                backend,
                fault: old.and_then(|d| d.fault.clone()),
            };
            device
                .state
                .validate(device.queue_count(), device.features(), &memory.memory())?;
            device.irq(&irq)?;
            let device = Arc::new(Mutex::new(device));
            let control = Arc::new(Control::new(RunState::Paused));
            workers.push(Worker::spawn(
                device.clone(),
                control.clone(),
                memory.clone(),
                irq.clone(),
            )?);
            routes.push(Route { device, control });
        }
        let pit = PitWorker::spawn(pit, RunState::Paused, irq.clone(), platform.pit_gsi)?;
        let bus = Arc::new(IoBus {
            pit: pit.device.clone(),
            pit_control: pit.control.clone(),
            routes,
            irq,
            memory,
            config_gate: Mutex::new(()),
            platform,
            platform_state: Mutex::new(platform_state),
            pm: Mutex::new(pm),
        });
        bus.restore_sci_level()?;
        let owner = DeviceReclaimer {
            handles: DeviceLocalHandles { pit, workers, bus },
            cleanup: cleanup.0.take().unwrap(),
        };
        let (abandoned, receiver) = mpsc::channel::<DeviceReclaimer>();
        let disposal = thread::Builder::new()
            .name("device-reclaimer".into())
            .spawn(move || {
                if let Ok(owner) = receiver.recv() {
                    let _ = owner.finish();
                }
            });
        match disposal {
            Ok(thread) => drop(thread),
            Err(error) => {
                let _ = owner.finish();
                return Err(error).context("spawn abandoned device reclaimer");
            }
        }
        let mut devices = Self {
            owner: Some(owner),
            abandoned,
            #[cfg(test)]
            flush_failure: None,
        };
        if initial_state == RunState::Running
            && let Err(error) = devices.resume()
        {
            let _ = devices.stop();
            return Err(error);
        }
        Ok(devices)
    }

    fn local(&self) -> &DeviceLocalHandles {
        &self.owner.as_ref().expect("live device owner").handles
    }

    fn local_mut(&mut self) -> &mut DeviceLocalHandles {
        &mut self.owner.as_mut().expect("live device owner").handles
    }

    pub(crate) fn stop_handle(&self) -> DeviceStopHandle {
        DeviceStopHandle {
            controls: std::iter::once(self.local().pit.control.clone())
                .chain(
                    self.local()
                        .workers
                        .iter()
                        .map(|worker| worker.control.clone()),
                )
                .collect(),
        }
    }

    pub fn io_bus(&self) -> Arc<IoBus> {
        self.local().bus.clone()
    }

    pub fn press_power_button(&mut self) -> Result<()> {
        self.local().bus.press_power_button()
    }

    /// Reapply after restoring KVM IRQ context, before opening vCPU admission.
    pub fn restore_sci_level(&self) -> Result<()> {
        self.local().bus.restore_sci_level()
    }

    /// Park vCPUs first so the barrier can drain all workers, even on failure.
    pub fn pause(&mut self) -> Result<()> {
        #[cfg(test)]
        let flush_failure = self.flush_failure.clone();
        self.local_mut().pause(
            #[cfg(test)]
            flush_failure.as_ref(),
        )
    }

    /// Outer-task preflight and IRQ publication, before admitting vCPUs.
    pub fn resume(&mut self) -> Result<()> {
        self.local_mut().resume()
    }

    /// Retry flush so a previous pause failure cannot yield a successful snapshot.
    pub fn record(&self) -> Result<DevicesRecord> {
        self.local().record(
            #[cfg(test)]
            self.flush_failure.as_ref(),
        )
    }

    pub(crate) fn snapshot_file(&self, id: &str) -> Result<std::fs::File> {
        self.local().snapshot_file(id)
    }

    #[cfg(test)]
    pub(crate) fn exit_worker_for_test(&mut self, index: usize) {
        self.local_mut().exit_worker_for_test(index);
    }

    /// Transfer the complete stopping owner to a runtime-owned outer task.
    pub(crate) fn into_reclaimer(mut self) -> DeviceReclaimer {
        self.owner.take().expect("live device owner")
    }

    /// Park vCPUs and release bus owners first; backend I/O can block indefinitely.
    pub fn stop(self) -> DeviceStopReport {
        self.into_reclaimer().finish()
    }

    /// Transfer requires AllQuiesced and commit proof before moving cleanup rights.
    #[allow(dead_code)]
    pub(crate) fn into_local_handles(self) -> (DeviceLocalHandles, DeviceCleanup) {
        self.into_reclaimer().into_local_handles()
    }
}

impl DeviceLocalHandles {
    fn request_stop(&self) {
        self.pit.request_stop();
        for worker in &self.workers {
            worker.request_stop();
        }
    }

    /// A committed source must close local resources without touching transferred backends.
    pub(crate) fn close(mut self) -> DeviceStopReport {
        if self.pit.thread.is_none() && self.workers.iter().all(|worker| worker.thread.is_none()) {
            return DeviceStopReport::default();
        }
        let report = self.stop_local_execution();
        // External bus clones also pin local fds; runtime must release them as
        // part of its vCPU barrier. They cannot admit new I/O once stop is requested.
        drop(self);
        report
    }

    fn stop_local_execution(&mut self) -> DeviceStopReport {
        self.pit.close_admission();
        for worker in &self.workers {
            worker.close_admission();
        }
        self.request_stop();
        let mut report = DeviceStopReport::default();
        report.capture("pit", self.pit.join());
        for worker in &mut self.workers {
            let id = stop_identity(&worker.id);
            report.capture(&id, worker.join());
        }
        for worker in &self.workers {
            let id = stop_identity(&worker.id);
            if worker.control.state.is_poisoned() {
                report.fail(&id, "device admission poisoned");
            }
            let device = match worker.device.lock() {
                Ok(device) => device,
                Err(error) => {
                    report.fail(&id, "device synchronization poisoned");
                    error.into_inner()
                }
            };
            if let Some(fault) = &device.fault {
                report.fail(&id, format!("device failed: {fault}"));
            }
            report.complete(id);
        }
        if self.pit.control.state.is_poisoned() {
            report.fail("pit", "PIT admission poisoned");
        }
        let mut pit = match self.pit.device.lock() {
            Ok(pit) => pit,
            Err(error) => {
                report.fail("pit", "PIT synchronization poisoned");
                error.into_inner()
            }
        };
        if let Some(fault) = pit.fault() {
            report.fail("pit", format!("PIT failed: {fault}"));
        }
        let now = Instant::now();
        pit.pause(now);
        drop(pit);
        report.complete("pit".into());
        let mut pm = match self.bus.pm.lock() {
            Ok(pm) => pm,
            Err(error) => {
                report.fail("pm", "PM synchronization poisoned");
                error.into_inner()
            }
        };
        pm.pause(now);
        drop(pm);
        report.complete("pm".into());
        report
    }

    /// Even Err guarantees quiescence: close ALL admission before draining ANY
    /// device, then freeze PM before fallible flush/validation. Poison prevents
    /// snapshot/resume, not the barrier. Caller has already parked every vCPU.
    // Blocking barrier/flush: outer task only.
    fn pause(&mut self, #[cfg(test)] flush_failure: Option<&DeviceId>) -> Result<()> {
        self.pit.close_admission();
        for worker in &self.workers {
            worker.close_admission();
        }
        self.pit.drain();
        for worker in &self.workers {
            worker.drain();
        }
        let now = Instant::now();
        self.pit
            .device
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pause(now);
        self.bus
            .pm
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pause(now);
        self.flush_backends(
            #[cfg(test)]
            flush_failure,
        )
    }

    /// Hold every admission lock through preflight and commit. No worker can
    /// run, exit, or poison these locks between validation and opening the gate;
    /// all fallible work precedes the first state change, so rollback is unnecessary.
    pub fn resume(&mut self) -> Result<()> {
        let mut pit_admission = lock(&self.pit.control.state)?;
        ensure!(
            *pit_admission == RunState::Paused && !self.pit.control.stopping(),
            "PIT worker is not paused or is stopping"
        );
        let mut admissions = Vec::new();
        for worker in &self.workers {
            let state = lock(&worker.control.state)?;
            ensure!(
                *state == RunState::Paused && !worker.control.stopping(),
                "device worker is not paused or is stopping"
            );
            admissions.push(state);
        }
        let mut pm = lock(&self.bus.pm)?;
        pm.paused_record()?;
        let mut pit = lock(&self.pit.device)?;
        pit.paused_record()?;
        ensure!(
            self.pit
                .thread
                .as_ref()
                .is_some_and(|thread| !thread.is_finished()),
            "PIT worker has exited"
        );
        for worker in &self.workers {
            ensure!(
                worker
                    .thread
                    .as_ref()
                    .is_some_and(|thread| !thread.is_finished()),
                "device worker has exited"
            );
            drop(lock(&worker.device)?);
        }
        // PM remains locked through the ioctl, preventing a late W1C/enable
        // write from being overwritten by a stale SCI level during replay.
        self.bus
            .irq
            .set_line(self.bus.platform.sci_gsi.0, pm.sci_level())?;
        let now = Instant::now();
        pm.resume(now);
        pit.resume(now);
        *pit_admission = RunState::Running;
        for state in &mut admissions {
            **state = RunState::Running;
        }
        drop(pit);
        drop(pm);
        drop(admissions);
        drop(pit_admission);
        self.pit.control.wake.notify_all();
        for worker in &self.workers {
            worker.control.wake.notify_all();
        }
        Ok(())
    }

    fn flush_backends(&self, #[cfg(test)] flush_failure: Option<&DeviceId>) -> Result<()> {
        for worker in &self.workers {
            ensure!(
                *lock(&worker.control.state)? == RunState::Paused,
                "pause devices before flushing"
            );
            let device = lock(&worker.device)?;
            #[cfg(test)]
            ensure!(
                flush_failure != Some(&device.allocation.id),
                "injected backend flush failure"
            );
            if let Backend::Block(block) = &device.backend {
                block.flush()?;
            }
        }
        ensure!(
            *lock(&self.pit.control.state)? == RunState::Paused,
            "pause PIT before flushing"
        );
        lock(&self.pit.device)?.paused_record()?;
        // PM poison is also local, but prevents a trustworthy snapshot or thaw.
        lock(&self.bus.pm)?.paused_record()?;
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn exit_worker_for_test(&mut self, index: usize) {
        let worker = &mut self.workers[index];
        *lock(&worker.control.state).unwrap() = RunState::Stopping;
        worker.control.wake.notify_all();
        worker.thread.take().unwrap().join().unwrap();
        *lock(&worker.control.state).unwrap() = RunState::Paused;
    }

    /// Caller must have parked vCPUs. Only paused devices can lend a backing-file
    /// capability; disk identity is independent of route or allocation order.
    pub(crate) fn snapshot_file(&self, id: &str) -> Result<std::fs::File> {
        for worker in &self.workers {
            ensure!(
                *lock(&worker.control.state)? == RunState::Paused,
                "pause devices before capturing disks"
            );
        }
        for route in &self.bus.routes {
            let device = lock(&route.device)?;
            if matches!(&device.allocation.id, DeviceId::Block(disk_id) if disk_id == id) {
                let Backend::Block(block) = &device.backend else {
                    anyhow::bail!("block/backend identity mismatch");
                };
                return block.snapshot_file();
            }
        }
        anyhow::bail!("disk {id} backing file missing")
    }

    /// Caller must have parked vCPUs before pausing devices. Refuses a live-worker
    /// record so no request is serialized halfway through backend I/O or used publication.
    fn record(&self, #[cfg(test)] flush_failure: Option<&DeviceId>) -> Result<DevicesRecord> {
        // Retry flush for each snapshot instead of remembering an error flag.
        // A failed pause flush must never silently produce a successful snapshot.
        self.flush_backends(
            #[cfg(test)]
            flush_failure,
        )?;
        let mut devices = Vec::new();
        for route in &self.bus.routes {
            let device = lock(&route.device)?;
            let backend = match &device.backend {
                Backend::Block(b) => BackendRecord::Block(b.record.clone()),
                Backend::Console(c) => BackendRecord::Console(c.record.clone()),
            };
            devices.push(DeviceRecord {
                allocation: device.allocation.clone(),
                pci: device.state.clone(),
                backend,
                fault: device.fault.clone(),
            });
        }
        Ok(DevicesRecord {
            version: 4,
            platform: self.bus.platform.clone(),
            platform_state: lock(&self.bus.platform_state)?.clone(),
            pm: lock(&self.bus.pm)?.paused_record()?,
            pit: lock(&self.pit.device)?.paused_record()?,
            devices,
        })
    }
}

impl Drop for DeviceLocalHandles {
    fn drop(&mut self) {
        self.request_stop();
    }
}

/// Immutable dispatch routing; only a target device, CF8 latch, or BAR reprogramming
/// admission is synchronized. Unknown/disabled accesses are harmless all-ones reads.
pub struct IoBus {
    pit: Arc<Mutex<Pit>>,
    pit_control: Arc<Control>,
    routes: Vec<Route>,
    irq: Arc<IrqLines>,
    memory: MemoryView,
    config_gate: Mutex<()>,
    platform: PlatformRecord,
    platform_state: Mutex<PlatformState>,
    pm: Mutex<Pm>,
}

impl IoBus {
    /// Retain the pending event on ioctl failure so publication can be retried.
    pub fn press_power_button(&self) -> Result<()> {
        let mut pm = lock(&self.pm)?;
        ensure!(!self.pit_control.stopping(), "devices are stopping");
        let level = pm.press_power_button(Instant::now());
        self.irq.set_line(self.platform.sci_gsi.0, level)
    }

    /// Caller has restored the KVM IRQ context and holds vCPU quiescence.
    pub fn restore_sci_level(&self) -> Result<()> {
        let pm = lock(&self.pm)?;
        ensure!(!self.pit_control.stopping(), "devices are stopping");
        self.irq.set_line(self.platform.sci_gsi.0, pm.sci_level())
    }

    pub fn take_effect(&self) -> Result<Option<BusEffect>> {
        Ok(lock(&self.platform_state)?.pending_effect.take())
    }

    pub fn pio_read(&self, port: u16, data: &mut [u8]) -> Result<()> {
        data.fill(0xff);
        if !valid_width(data.len(), false) || self.pit_control.stopping() {
            return Ok(());
        }
        if let Some(offset) = self.pit_offset(port) {
            if data.len() == 1 {
                let _admission = lock(&self.pit_control.state)?;
                if self.pit_control.stopping() {
                    return Ok(());
                }
                data[0] = lock(&self.pit)?.read(offset, Instant::now());
                self.pit_control.wake.notify_one();
            }
            return Ok(());
        }
        if (port == 0x60 || port == 0x64) && data.len() == 1 {
            data[0] = vm_superio::I8042Device::new(ResetEffect(&self.platform_state))
                .read((port - 0x60) as u8);
            return Ok(());
        }
        if port == 0xcf9 && data.len() == 1 {
            data[0] = lock(&self.platform_state)?.reset_control;
            return Ok(());
        }
        if port >= 0xcf8 && u32::from(port) + data.len() as u32 <= 0xcfc {
            let state = lock(&self.platform_state)?;
            let start = usize::from(port - 0xcf8);
            data.copy_from_slice(&state.config_address.to_le_bytes()[start..start + data.len()]);
        } else if port >= 0xcfc && u32::from(port) + data.len() as u32 <= 0xd00 {
            let address = lock(&self.platform_state)?.config_address;
            if let Some((bdf, register)) = decode_legacy(address, port) {
                self.config_read(bdf, register, data)?;
            }
        } else if let Some(offset) = self.pm_offset(port, data.len()) {
            // Sample time after taking the target lock; concurrent writes may
            // have rebased the clock while this vCPU waited for admission.
            let pm = lock(&self.pm)?;
            pm.read(offset, data, Instant::now());
        }
        Ok(())
    }

    pub fn pio_write(&self, port: u16, data: &[u8]) -> Result<()> {
        if !valid_width(data.len(), false) || self.pit_control.stopping() {
            return Ok(());
        }
        if let Some(offset) = self.pit_offset(port) {
            if data.len() == 1 {
                let _admission = lock(&self.pit_control.state)?;
                if self.pit_control.stopping() {
                    return Ok(());
                }
                lock(&self.pit)?.write(offset, data[0], Instant::now());
                self.pit_control.wake.notify_one();
            }
            return Ok(());
        }
        if (port == 0x60 || port == 0x64) && data.len() == 1 {
            vm_superio::I8042Device::new(ResetEffect(&self.platform_state))
                .write((port - 0x60) as u8, data[0])?;
        } else if port == 0xcf9 && data.len() == 1 {
            let mut state = lock(&self.platform_state)?;
            state.reset_control = data[0];
            if data[0] & 4 != 0 {
                state.pending_effect = Some(
                    state
                        .pending_effect
                        .unwrap_or(BusEffect::Reset)
                        .max(BusEffect::Reset),
                );
            }
        } else if port >= 0xcf8 && u32::from(port) + data.len() as u32 <= 0xcfc {
            let mut state = lock(&self.platform_state)?;
            let mut bytes = state.config_address.to_le_bytes();
            let start = usize::from(port - 0xcf8);
            bytes[start..start + data.len()].copy_from_slice(data);
            state.config_address = u32::from_le_bytes(bytes);
        } else if port >= 0xcfc && u32::from(port) + data.len() as u32 <= 0xd00 {
            let address = lock(&self.platform_state)?.config_address;
            if let Some((bdf, register)) = decode_legacy(address, port) {
                self.config_write(bdf, register, data)?;
            }
        } else if let Some(offset) = self.pm_offset(port, data.len()) {
            let effect = {
                let mut pm = lock(&self.pm)?;
                if self.pit_control.stopping() {
                    return Ok(());
                }
                let effect = pm.write(offset, data, Instant::now());
                // Keep PM locked through publication: concurrent vCPU writes
                // must not publish an older level after W1C/enable/control.
                self.irq.set_line(self.platform.sci_gsi.0, pm.sci_level())?;
                effect
            };
            if let Some(effect) = effect {
                let mut state = lock(&self.platform_state)?;
                state.pending_effect = Some(state.pending_effect.unwrap_or(effect).max(effect));
            }
        }
        Ok(())
    }

    fn pit_offset(&self, port: u16) -> Option<u16> {
        if (self.platform.pit_counter_port..self.platform.pit_counter_port + 3).contains(&port) {
            Some(port - self.platform.pit_counter_port)
        } else if port == self.platform.pit_control_port {
            Some(3)
        } else if port == self.platform.speaker_port {
            Some(4)
        } else {
            None
        }
    }

    fn pm_offset(&self, port: u16, len: usize) -> Option<u16> {
        for (base, size, offset) in [
            (self.platform.pm_event_port, 4, 0),
            (self.platform.pm_control_port, 2, 4),
            (self.platform.pm_timer_port, 4, 8),
        ] {
            if port >= base && u32::from(port) + len as u32 <= u32::from(base) + size {
                return Some(port - base + offset);
            }
        }
        None
    }

    pub fn mmio_read(&self, address: u64, data: &mut [u8]) -> Result<()> {
        data.fill(0xff);
        if !valid_width(data.len(), true) || self.pit_control.stopping() {
            return Ok(());
        }
        if let Some((bdf, register)) = decode_ecam(address, data.len()) {
            return self.config_read(bdf, register, data);
        }
        for route in &self.routes {
            let mut device = lock(&route.device)?;
            if route.control.stopping() {
                return Ok(());
            }
            if mapped(&device.state, address, data.len()) {
                let offset = address - device.state.bar;
                device.mmio_read(offset, data);
                device.irq(&self.irq)?;
                break;
            }
        }
        Ok(())
    }

    pub fn mmio_write(&self, address: u64, data: &[u8]) -> Result<()> {
        if !valid_width(data.len(), true) || self.pit_control.stopping() {
            return Ok(());
        }
        if let Some((bdf, register)) = decode_ecam(address, data.len()) {
            return self.config_write(bdf, register, data);
        }
        for route in &self.routes {
            let mut device = lock(&route.device)?;
            if route.control.stopping() {
                return Ok(());
            }
            if mapped(&device.state, address, data.len()) {
                let offset = address - device.state.bar;
                let wake = device.mmio_write(offset, data, &self.memory.memory());
                device.irq(&self.irq)?;
                if wake {
                    route.control.wake.notify_one();
                }
                break;
            }
        }
        Ok(())
    }

    fn config_read(&self, bdf: Bdf, register: usize, data: &mut [u8]) -> Result<()> {
        data.fill(0xff);
        if bdf == PlatformRecord::default().bridge {
            pci::root_config(register, data);
            return Ok(());
        }
        for route in &self.routes {
            let device = lock(&route.device)?;
            if device.allocation.bdf == bdf {
                device.config_read(register, data);
                break;
            }
        }
        Ok(())
    }

    fn config_write(&self, bdf: Bdf, register: usize, data: &[u8]) -> Result<()> {
        let _admission = lock(&self.config_gate)?;
        for (index, route) in self.routes.iter().enumerate() {
            let mut device = lock(&route.device)?;
            if route.control.stopping() {
                return Ok(());
            }
            if device.allocation.bdf != bdf {
                continue;
            }
            let mut allow_bar = true;
            if let Some(proposed) = device.proposed_bar(register, data)
                && proposed != u32::MAX
            {
                let base = u64::from(proposed & !(BAR_SIZE as u32 - 1));
                allow_bar = valid_bar(base);
                for (other, other_route) in self.routes.iter().enumerate() {
                    if index != other && overlap(base, lock(&other_route.device)?.state.bar) {
                        allow_bar = false;
                    }
                }
            }
            device.config_write(register, data, allow_bar);
            device.irq(&self.irq)?;
            route.control.wake.notify_one();
            break;
        }
        Ok(())
    }
}

struct ResetEffect<'a>(&'a Mutex<PlatformState>);

impl vm_superio::Trigger for ResetEffect<'_> {
    type E = anyhow::Error;

    fn trigger(&self) -> Result<()> {
        let mut state = lock(self.0)?;
        state.pending_effect = Some(
            state
                .pending_effect
                .unwrap_or(BusEffect::Reset)
                .max(BusEffect::Reset),
        );
        Ok(())
    }
}

fn valid_width(len: usize, mmio: bool) -> bool {
    matches!(len, 1 | 2 | 4) || (mmio && len == 8)
}

fn mapped(state: &PciRecord, address: u64, len: usize) -> bool {
    state.command & 2 != 0
        && address >= state.bar
        && address
            .checked_add(len as u64)
            .is_some_and(|end| end <= state.bar + BAR_SIZE)
}

fn decode_legacy(address: u32, port: u16) -> Option<(Bdf, usize)> {
    if address & (1 << 31) == 0 {
        return None;
    }
    Some((
        Bdf {
            segment: 0,
            bus: (address >> 16) as u8,
            device: ((address >> 11) & 31) as u8,
            function: ((address >> 8) & 7) as u8,
        },
        (address as usize & 0xfc) + usize::from(port - 0xcfc),
    ))
}

fn decode_ecam(address: u64, len: usize) -> Option<(Bdf, usize)> {
    let offset = address.checked_sub(ECAM_START)?;
    if offset >= ECAM_SIZE || (offset & 0xfff) + len as u64 > 4096 {
        return None;
    }
    Some((
        Bdf {
            segment: 0,
            bus: (offset >> 20) as u8,
            device: ((offset >> 15) & 31) as u8,
            function: ((offset >> 12) & 7) as u8,
        },
        (offset & 0xfff) as usize,
    ))
}

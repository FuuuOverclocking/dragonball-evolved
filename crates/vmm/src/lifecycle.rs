//! Pure phase rules and convergence, wrapped in an owning typestate VM.

mod decision;
use std::collections::{BTreeMap, BTreeSet};
use std::marker::PhantomData;
use std::num::NonZeroU32;

use anyhow::{Context, Result, ensure};
use api::boot::BootConfig;
use api::disk::DiskConfig;
use api::machine::ConsoleConfig;
use api::{ApiError, ApiResult};
pub use decision::*;
use kvm_ioctls::Cap;
use tokio::sync::mpsc;

use crate::ProcessContext;
use crate::boot::BootPlan;
use crate::devices::Devices;
use crate::memory::{
    AddressMap, Backing, GuestMemory, MapRequest, MemoryLayout, PhysBits, RamSize,
};
use crate::snapshot::{RestoredDisks, Timers};
pub use crate::vcpu::VcpuHandle;
use crate::vcpu::{IoExit, StateCapabilities, VcpuRecord};

pub type VmmExitStatus = Result<()>;

#[derive(Debug, Clone, Default)]
pub struct ConfigDraft {
    pub cpus: Option<u32>,
    pub memory_mib: Option<u32>,
    pub console: Option<ConsoleConfig>,
    pub boot: Option<BootConfig>,
    pub disks: Vec<DiskConfig>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct VmSpec {
    pub vcpus: NonZeroU32,
    pub ram: RamSize,
    pub console: ConsoleConfig,
    pub boot: BootConfig,
    pub disks: Vec<DiskConfig>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigProblem {
    MissingBoot,
    ZeroCpus,
    TooManyCpus(u32),
    ZeroMemory,
    DuplicateDiskId(String),
    EmptyDiskId,
    MultipleRootDisks,
}

impl ConfigDraft {
    pub fn edit(mut self, edit: ConfigEdit) -> Self {
        match edit {
            ConfigEdit::SetCpus(cpus) => self.cpus = Some(cpus),
            ConfigEdit::SetMemoryMib(mib) => self.memory_mib = Some(mib),
            ConfigEdit::SetConsole(console) => self.console = Some(console),
            ConfigEdit::SetBoot(boot) => self.boot = Some(boot),
            ConfigEdit::AddDisk(disk) => self.disks.push(disk),
        }
        self
    }

    pub fn validate(&self) -> Result<VmSpec, Vec<ConfigProblem>> {
        let problems = self.problems();
        if !problems.is_empty() {
            return Err(problems);
        }
        let (boot, disks) = self.boot_and_disks();
        Ok(VmSpec {
            vcpus: NonZeroU32::new(self.cpus.unwrap_or(1)).expect("validated CPUs"),
            ram: RamSize::from_mib(self.memory_mib.unwrap_or(128)).expect("validated RAM"),
            console: self.console.clone().unwrap_or_default(),
            boot,
            disks,
        })
    }

    pub fn problems(&self) -> Vec<ConfigProblem> {
        let mut problems = Vec::new();
        let cpus = self.cpus.unwrap_or(1);
        if cpus == 0 {
            problems.push(ConfigProblem::ZeroCpus);
        }
        if cpus > crate::acpi::MAX_VCPUS {
            problems.push(ConfigProblem::TooManyCpus(cpus));
        }
        if self.memory_mib.unwrap_or(128) == 0 {
            problems.push(ConfigProblem::ZeroMemory);
        }
        if self.boot.is_none() {
            problems.push(ConfigProblem::MissingBoot);
        }
        let mut ids = BTreeSet::new();
        for disk in &self.disks {
            if disk.id.is_empty() {
                problems.push(ConfigProblem::EmptyDiskId);
            }
            if !ids.insert(&disk.id) {
                problems.push(ConfigProblem::DuplicateDiskId(disk.id.clone()));
            }
        }
        if self.disks.iter().filter(|disk| disk.root).count() > 1 {
            problems.push(ConfigProblem::MultipleRootDisks);
        }
        problems
    }

    fn boot_and_disks(&self) -> (BootConfig, Vec<DiskConfig>) {
        let mut disks = self.disks.clone();
        // Disk order determines Linux virtio-blk names. Put the single root
        // disk first; replay this recorded order instead of sorting on restore.
        if let Some(index) = disks.iter().position(|disk| disk.root) {
            let root = disks.remove(index);
            disks.insert(0, root);
        }
        let mut boot = self.boot.clone().expect("validated boot");
        if disks.iter().any(|disk| disk.root)
            && !boot
                .cmdline
                .as_deref()
                .unwrap_or("")
                .split_whitespace()
                .any(|arg| arg.starts_with("root="))
        {
            let cmdline = boot
                .cmdline
                .get_or_insert_with(|| crate::boot::DEFAULT_CMDLINE.to_owned());
            if !cmdline.is_empty() {
                cmdline.push(' ');
            }
            cmdline.push_str("root=/dev/vda");
        }
        (boot, disks)
    }
}

pub mod state {
    pub struct Built;
    pub struct Running;
    pub struct Pausing;
    pub struct Paused;
    pub struct Stopping;
}
mod sealed {
    pub trait Sealed {}
}
pub trait Stoppable: sealed::Sealed {}
impl sealed::Sealed for state::Built {}
impl sealed::Sealed for state::Running {}
impl sealed::Sealed for state::Pausing {}
impl sealed::Sealed for state::Paused {}
impl Stoppable for state::Built {}
impl Stoppable for state::Running {}
impl Stoppable for state::Pausing {}
impl Stoppable for state::Paused {}

pub struct Vcpus {
    pub(crate) handles: BTreeMap<VcpuId, VcpuHandle>,
    reports: mpsc::UnboundedReceiver<(VcpuId, VcpuReport)>,
    exited: BTreeSet<VcpuId>,
}
impl Vcpus {
    fn ids(&self) -> BTreeSet<VcpuId> {
        self.handles.keys().copied().collect()
    }
    pub(crate) fn records(&self) -> Result<Vec<VcpuRecord>> {
        self.handles.values().map(VcpuHandle::record).collect()
    }
}
impl Drop for Vcpus {
    fn drop(&mut self) {
        // Kick all before joining any, including startup partial failure.
        for handle in self.handles.values() {
            handle.exit();
        }
        self.handles.clear();
    }
}

/// Field declaration order is drop order: workers, devices, VM fd, memory.
/// The VM fd removes slots before memory mappings can be released.
pub struct Vm<S> {
    pub(crate) vcpus: Vcpus,
    pub(crate) devices: Devices,
    pub(crate) vm_fd: kvm_ioctls::VmFd,
    pub(crate) memory: GuestMemory,
    pub(crate) spec: VmSpec,
    pub(crate) restored_disks: Option<crate::snapshot::RestoredDisks>,
    pub(crate) timers: Timers,
    _state: PhantomData<S>,
}
impl<S> Vm<S> {
    fn cast<T>(self) -> Vm<T> {
        Vm {
            vcpus: self.vcpus,
            devices: self.devices,
            vm_fd: self.vm_fd,
            memory: self.memory,
            spec: self.spec,
            restored_disks: self.restored_disks,
            timers: self.timers,
            _state: PhantomData,
        }
    }
}

pub(crate) fn physical_bits(ctx: &ProcessContext) -> Result<PhysBits> {
    let cpuid = ctx
        .kvm_ctx
        .fd
        .get_supported_cpuid(kvm_bindings::KVM_MAX_CPUID_ENTRIES)?;
    let bits = cpuid
        .as_slice()
        .iter()
        .find(|entry| entry.function == 0x8000_0008)
        .map(|entry| (entry.eax & 0xff) as u8)
        .unwrap_or(36);
    PhysBits::new(bits.min(52)).context("invalid host physical address width")
}

pub(crate) fn create_vm(ctx: &ProcessContext) -> Result<kvm_ioctls::VmFd> {
    ensure!(
        ctx.kvm_ctx.fd.check_extension(Cap::ImmediateExit),
        "KVM immediate_exit required"
    );
    let vm = ctx.kvm_ctx.fd.create_vm()?;
    vm.set_tss_address(crate::memory::x86_64::KVM_TSS_START as usize)?;
    vm.create_irq_chip()?;
    vm.create_pit2(kvm_bindings::kvm_pit_config {
        flags: kvm_bindings::KVM_PIT_SPEAKER_DUMMY,
        ..Default::default()
    })?;
    Ok(vm)
}

/// Spawns parked workers only after all vCPU fds have been configured. The
/// temporary Vcpus owner joins partial startup before any device/VM teardown.
pub(crate) fn spawn_vcpus(
    fds: Vec<(VcpuId, kvm_ioctls::VcpuFd)>,
    devices: &Devices,
    caps: &StateCapabilities,
) -> Result<Vcpus> {
    let (tx, reports) = mpsc::unbounded_channel();
    let mut vcpus = Vcpus {
        handles: BTreeMap::new(),
        reports,
        exited: BTreeSet::new(),
    };
    for (id, fd) in fds {
        let bus = devices.io_bus();
        let worker = VcpuHandle::spawn(id, fd, caps.clone(), tx.clone(), move |exit| {
            dispatch_io(&bus, exit)
        })?;
        vcpus.handles.insert(id, worker);
    }
    Ok(vcpus)
}

fn dispatch_io(bus: &crate::devices::IoBus, exit: IoExit<'_>) -> Result<Option<StopReason>> {
    match exit {
        IoExit::PioRead(port, data) => bus.pio_read(port, data)?,
        IoExit::PioWrite(port, data) => bus.pio_write(port, data)?,
        IoExit::MmioRead(address, data) => bus.mmio_read(address, data)?,
        IoExit::MmioWrite(address, data) => bus.mmio_write(address, data)?,
    }
    Ok(bus.take_effect()?.map(|effect| match effect {
        crate::devices::BusEffect::Reset => StopReason::GuestReset,
        crate::devices::BusEffect::PowerOff => StopReason::GuestPowerOff,
    }))
}

/// Startup has no published Machine until every fallible step succeeds.
pub fn build(spec: &VmSpec, ctx: &ProcessContext) -> Result<Vm<state::Built>> {
    ensure!(
        spec.vcpus.get() <= crate::acpi::MAX_VCPUS
            && spec.vcpus.get() as usize <= ctx.kvm_ctx.fd.get_max_vcpus(),
        "unsupported vCPU count"
    );
    let map = AddressMap::plan(&MapRequest { boot_ram: spec.ram }, physical_bits(ctx)?)
        .map_err(|error| anyhow::anyhow!("address map: {error:?}"))?;
    let layout = MemoryLayout::boot(&map);
    let boot = BootPlan::prepare(&spec.boot, spec.vcpus.get(), &map, &layout)?;
    // Declaration order on startup matters too. If a subsequent step fails,
    // drop the VM fd before mappings (registered slots still reference them).
    let vm_fd = create_vm(ctx)?;
    let memory = GuestMemory::realize(
        &vm_fd,
        map.clone(),
        boot.ledger().clone(),
        &layout,
        &Backing::AnonymousPrivate,
    )?;
    // Wrap all realized resources immediately to retain ordered teardown even
    // if loading boot images or device construction fails.
    let build_resources = (|| -> Result<_> {
        boot.load(&memory.view())?;
        let devices = Devices::new(spec, &vm_fd, memory.view(), &map)?;
        let fds = (|| -> Result<_> {
            let mut fds = Vec::new();
            for id in 0..spec.vcpus.get() {
                let fd = vm_fd.create_vcpu(id as u64)?;
                crate::boot::configure_vcpu(
                    &fd,
                    id,
                    &ctx.kvm_ctx,
                    boot.pvh_entry(),
                    boot.start_info(),
                )?;
                fds.push((VcpuId(id), fd));
            }
            let caps = StateCapabilities::discover(&ctx.kvm_ctx.fd)?;
            spawn_vcpus(fds, &devices, &caps)
        })();
        match fds {
            Ok(vcpus) => Ok((vcpus, devices)),
            Err(error) => {
                drop(devices);
                Err(error)
            }
        }
    })();
    match build_resources {
        Ok((vcpus, devices)) => Ok(Vm {
            vcpus,
            devices,
            vm_fd,
            memory,
            spec: spec.clone(),
            restored_disks: None,
            timers: Timers::InPlace,
            _state: PhantomData,
        }),
        Err(error) => {
            drop(vm_fd);
            drop(memory);
            Err(error)
        }
    }
}

impl Vm<state::Built> {
    pub fn start(self) -> Vm<state::Running> {
        // Initial devices are already active; workers are the only boot barrier.
        for handle in self.vcpus.handles.values() {
            handle.run();
        }
        self.cast()
    }
}
impl Vm<state::Running> {
    pub fn pause(self) -> (Vm<state::Pausing>, PauseTally) {
        let tally = PauseTally::new(self.vcpus.ids());
        for handle in self.vcpus.handles.values() {
            handle.park();
        }
        (self.cast(), tally)
    }
}
impl Vm<state::Pausing> {
    pub fn settle(self, _proof: AllParked) -> Vm<state::Paused> {
        self.cast()
    }
    // Device pause always establishes quiescence, even when backend flush or
    // validation fails. Paused is safe to publish; snapshot must retry flush.
    fn freeze_devices(&mut self) -> Result<()> {
        self.devices.pause()
    }
}
impl Vm<state::Paused> {
    fn run(self) -> Vm<state::Running> {
        for handle in self.vcpus.handles.values() {
            handle.run();
        }
        self.cast()
    }
    fn thaw_devices(&mut self) -> Result<()> {
        // Keep device admission closed across LAPIC GET/SET to avoid overwriting delivered IRQs.
        self.timers.arm_lapics(&self.vcpus)?;
        self.devices.resume()?;
        if let Err(error) = self.timers.arm_pit(&self.vm_fd) {
            return match self.devices.pause() {
                Ok(()) => Err(error),
                Err(freeze) => {
                    Err(error.context(format!("device refreeze also failed: {freeze:#}")))
                }
            };
        }
        Ok(())
    }
    pub fn save_snapshot(
        &mut self,
        config: &api::lifecycle::SnapshotConfig,
        ctx: &ProcessContext,
    ) -> Result<()> {
        crate::snapshot::save(self, config, ctx)
    }
    pub(crate) fn from_restored(
        vcpus: Vcpus,
        devices: Devices,
        vm_fd: kvm_ioctls::VmFd,
        memory: GuestMemory,
        spec: VmSpec,
        restored_disks: RestoredDisks,
        timers: Timers,
    ) -> Self {
        Self {
            vcpus,
            devices,
            vm_fd,
            memory,
            spec,
            restored_disks: Some(restored_disks),
            timers,
            _state: PhantomData,
        }
    }
}
impl<S: Stoppable> Vm<S> {
    pub fn stop(self, reason: StopReason) -> (Vm<state::Stopping>, ExitTally) {
        let mut tally = ExitTally::new(self.vcpus.ids(), reason);
        for id in &self.vcpus.exited {
            tally = tally.record(*id, VcpuReport::Exited);
        }
        for handle in self.vcpus.handles.values() {
            handle.exit();
        }
        (self.cast(), tally)
    }
}
impl Vm<state::Stopping> {
    pub fn reap(self, _proof: AllExited) {
        drop(self);
    }
}

pub enum Machine {
    Configuring(ConfigDraft),
    Built(Vm<state::Built>),
    Running(Vm<state::Running>),
    Pausing {
        vm: Vm<state::Pausing>,
        tally: PauseTally,
        waiters: Vec<RequestId>,
    },
    Paused(Vm<state::Paused>),
    Stopping {
        vm: Vm<state::Stopping>,
        tally: ExitTally,
    },
    Stopped(StopReason),
}
pub type Replies = Vec<(RequestId, ApiResult<()>)>;

fn reject(reason: rules::Rejection) -> ApiResult<()> {
    Err(ApiError::msg(format!("operation rejected: {reason:?}")))
}
fn operation_error(error: anyhow::Error) -> ApiResult<()> {
    Err(ApiError::msg(format!("{error:#}")))
}
fn begin_stop<S: Stoppable>(vm: Vm<S>, reason: StopReason) -> Machine {
    let (vm, tally) = vm.stop(reason);
    match tally.verdict() {
        ExitVerdict::Pending(tally) => Machine::Stopping { vm, tally },
        ExitVerdict::Exited(proof, reason) => {
            vm.reap(proof);
            Machine::Stopped(reason)
        }
    }
}

impl Machine {
    pub fn phase(&self) -> Phase {
        match self {
            Self::Configuring(_) => Phase::Configuring,
            Self::Built(_) => Phase::Built,
            Self::Running(_) => Phase::Running,
            Self::Pausing { .. } => Phase::Pausing,
            Self::Paused(_) => Phase::Paused,
            Self::Stopping { .. } => Phase::Stopping,
            Self::Stopped(_) => Phase::Stopped,
        }
    }
    fn vcpus_mut(&mut self) -> Option<&mut Vcpus> {
        match self {
            Self::Built(vm) => Some(&mut vm.vcpus),
            Self::Running(vm) => Some(&mut vm.vcpus),
            Self::Pausing { vm, .. } => Some(&mut vm.vcpus),
            Self::Paused(vm) => Some(&mut vm.vcpus),
            Self::Stopping { vm, .. } => Some(&mut vm.vcpus),
            _ => None,
        }
    }
    pub(crate) async fn next_report(&mut self) -> Option<(VcpuId, VcpuReport)> {
        match self.vcpus_mut() {
            Some(vcpus) => match vcpus.reports.recv().await {
                Some(report) => Some(report),
                None => vcpus
                    .handles
                    .keys()
                    .find(|id| !vcpus.exited.contains(id))
                    .map(|id| (*id, VcpuReport::Exited)),
            },
            None => std::future::pending().await,
        }
    }

    pub fn step(mut self, input: Input, ctx: &ProcessContext) -> (Machine, Replies) {
        // Retain already observed exits before entering Stopping. Otherwise an
        // unexpected Exited report would start waiting for a second Exited
        // report that can never arrive.
        if let Input::Vcpu(id, VcpuReport::Exited) = &input
            && let Some(vcpus) = self.vcpus_mut()
            && vcpus.handles.contains_key(id)
        {
            vcpus.exited.insert(*id);
        }
        match input {
            Input::Op(id, op) => self.operation(id, op, ctx),
            Input::Vcpu(id, report) => self.report(id, report),
        }
    }

    fn operation(self, id: RequestId, op: Op, ctx: &ProcessContext) -> (Machine, Replies) {
        let mut replies = Vec::new();
        let (machine, reply) = match self {
            Self::Configuring(draft) => match rules::configuring(op) {
                rules::FromConfiguring::Edit(edit) => (Self::Configuring(draft.edit(edit)), Ok(())),
                rules::FromConfiguring::Build { then_start } => {
                    let built = draft
                        .validate()
                        .map_err(|errors| anyhow::anyhow!("invalid VM configuration: {errors:?}"))
                        .and_then(|spec| build(&spec, ctx));
                    match built {
                        Ok(vm) => (
                            if then_start {
                                Self::Running(vm.start())
                            } else {
                                Self::Built(vm)
                            },
                            Ok(()),
                        ),
                        Err(error) => (Self::Configuring(draft), operation_error(error)),
                    }
                }
                rules::FromConfiguring::Restore(config) => {
                    match crate::snapshot::restore(&config, ctx) {
                        Ok(vm) => (Self::Paused(vm), Ok(())),
                        Err(error) => (Self::Configuring(draft), operation_error(error)),
                    }
                }
                rules::FromConfiguring::Exit => (Self::Stopped(StopReason::HostRequest), Ok(())),
                rules::FromConfiguring::Reject(reason) => {
                    (Self::Configuring(draft), reject(reason))
                }
            },
            Self::Built(vm) => match rules::built(&op) {
                rules::FromBuilt::Start => (Self::Running(vm.start()), Ok(())),
                rules::FromBuilt::Done => (Self::Built(vm), Ok(())),
                rules::FromBuilt::Stop => (begin_stop(vm, StopReason::HostRequest), Ok(())),
                rules::FromBuilt::Reject(reason) => (Self::Built(vm), reject(reason)),
            },
            Self::Running(vm) => match rules::running(&op) {
                rules::FromRunning::Pause => {
                    let (vm, tally) = vm.pause();
                    return (
                        Self::Pausing {
                            vm,
                            tally,
                            waiters: vec![id],
                        },
                        replies,
                    );
                }
                rules::FromRunning::Done => (Self::Running(vm), Ok(())),
                rules::FromRunning::Stop => (begin_stop(vm, StopReason::HostRequest), Ok(())),
                rules::FromRunning::Reject(reason) => (Self::Running(vm), reject(reason)),
            },
            Self::Pausing {
                vm,
                tally,
                mut waiters,
            } => match rules::pausing(&op) {
                rules::FromPausing::Join => {
                    waiters.push(id);
                    return (Self::Pausing { vm, tally, waiters }, replies);
                }
                rules::FromPausing::Stop => {
                    for waiter in waiters {
                        replies.push((waiter, reject(rules::Rejection::ShuttingDown)));
                    }
                    (begin_stop(vm, StopReason::HostRequest), Ok(()))
                }
                rules::FromPausing::Reject(reason) => {
                    (Self::Pausing { vm, tally, waiters }, reject(reason))
                }
            },
            Self::Paused(mut vm) => match rules::paused(&op) {
                rules::FromPaused::Resume => match vm.thaw_devices() {
                    Ok(()) => (Self::Running(vm.run()), Ok(())),
                    // Device resume preflights every worker before opening any
                    // admission. A local failure leaves both devices and vCPUs parked.
                    Err(error) => (Self::Paused(vm), operation_error(error)),
                },
                rules::FromPaused::Save(config) => {
                    let result = vm
                        .save_snapshot(&config, ctx)
                        .map_err(|error| ApiError::msg(format!("{error:#}")));
                    (Self::Paused(vm), result)
                }
                rules::FromPaused::Done => (Self::Paused(vm), Ok(())),
                rules::FromPaused::Stop => (begin_stop(vm, StopReason::HostRequest), Ok(())),
                rules::FromPaused::Reject(reason) => (Self::Paused(vm), reject(reason)),
            },
            Self::Stopping { vm, tally } => match rules::stopping(&op) {
                rules::FromStopping::Done => (Self::Stopping { vm, tally }, Ok(())),
                rules::FromStopping::Reject(reason) => {
                    (Self::Stopping { vm, tally }, reject(reason))
                }
            },
            Self::Stopped(reason) => (
                Self::Stopped(reason),
                if op == Op::ShutdownVmm {
                    Ok(())
                } else {
                    reject(rules::Rejection::ShuttingDown)
                },
            ),
        };
        replies.push((id, reply));
        (machine, replies)
    }

    fn report(self, id: VcpuId, report: VcpuReport) -> (Machine, Replies) {
        let mut replies = Vec::new();
        let machine = match self {
            Self::Pausing {
                mut vm,
                tally,
                waiters,
            } => match tally.record(id, report).verdict() {
                PauseVerdict::Pending(tally) => Self::Pausing { vm, tally, waiters },
                PauseVerdict::Parked(proof) => match vm.freeze_devices() {
                    Ok(()) => {
                        for waiter in waiters {
                            replies.push((waiter, Ok(())));
                        }
                        Self::Paused(vm.settle(proof))
                    }
                    Err(error) => {
                        for waiter in waiters {
                            replies.push((
                                waiter,
                                Err(ApiError::msg(format!("device freeze failed: {error:#}"))),
                            ));
                        }
                        // pause closes all admission and drains every worker even
                        // on failure. Flush errors affect snapshot I/O, not quiescence.
                        Self::Paused(vm.settle(proof))
                    }
                },
                PauseVerdict::Stop(reason) => {
                    for waiter in waiters {
                        replies.push((waiter, reject(rules::Rejection::ShuttingDown)));
                    }
                    begin_stop(vm, reason)
                }
            },
            Self::Stopping { vm, tally } => match tally.record(id, report).verdict() {
                ExitVerdict::Pending(tally) => Self::Stopping { vm, tally },
                ExitVerdict::Exited(proof, reason) => {
                    vm.reap(proof);
                    Self::Stopped(reason)
                }
            },
            Self::Built(vm) if vm.vcpus.handles.contains_key(&id) => match stray_report(id, report)
            {
                Some(reason) => begin_stop(vm, reason),
                None => Self::Built(vm),
            },
            Self::Running(vm) if vm.vcpus.handles.contains_key(&id) => {
                match stray_report(id, report) {
                    Some(reason) => begin_stop(vm, reason),
                    None => Self::Running(vm),
                }
            }
            Self::Paused(vm) if vm.vcpus.handles.contains_key(&id) => {
                match stray_report(id, report) {
                    Some(reason) => begin_stop(vm, reason),
                    None => Self::Paused(vm),
                }
            }
            machine => machine,
        };
        (machine, replies)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn boot() -> BootConfig {
        BootConfig {
            kernel: "/kernel".into(),
            cmdline: None,
            initrd: None,
        }
    }
    fn disk(id: &str, root: bool) -> DiskConfig {
        DiskConfig {
            id: id.into(),
            path: "/disk".into(),
            root,
            read_only: false,
        }
    }

    #[test]
    fn reports_all_configuration_errors() {
        let draft = ConfigDraft {
            cpus: Some(0),
            memory_mib: Some(0),
            disks: vec![disk("a", true), disk("a", true)],
            ..Default::default()
        };
        assert_eq!(
            draft.validate().unwrap_err(),
            vec![
                ConfigProblem::ZeroCpus,
                ConfigProblem::ZeroMemory,
                ConfigProblem::MissingBoot,
                ConfigProblem::DuplicateDiskId("a".into()),
                ConfigProblem::MultipleRootDisks
            ]
        );
        assert!(
            ConfigDraft {
                cpus: Some(256),
                boot: Some(boot()),
                ..Default::default()
            }
            .validate()
            .unwrap_err()
            .contains(&ConfigProblem::TooManyCpus(256))
        );
    }
    #[test]
    fn cpu_limit_matches_acpi_apic_id_boundary() {
        let mut draft = ConfigDraft {
            cpus: Some(254),
            boot: Some(boot()),
            ..Default::default()
        };
        assert_eq!(crate::acpi::MAX_VCPUS, 254);
        assert_eq!(draft.validate().unwrap().vcpus.get(), 254);
        draft.cpus = Some(255);
        assert_eq!(
            draft.validate().unwrap_err(),
            vec![ConfigProblem::TooManyCpus(255)]
        );
    }

    #[test]
    fn root_cmdline_is_added_once_and_recorded_order_puts_root_first() {
        let mut draft = ConfigDraft {
            boot: Some(boot()),
            disks: vec![disk("data", false), disk("root", true)],
            ..Default::default()
        };
        assert!(draft.problems().is_empty());
        let (prepared, disks) = draft.boot_and_disks();
        assert_eq!(
            prepared.cmdline.as_deref(),
            Some("console=hvc0 root=/dev/vda")
        );
        assert_eq!(disks[0].id, "root");
        assert_eq!(disks[1].id, "data");
        draft.boot.as_mut().unwrap().cmdline = Some(String::new());
        assert_eq!(
            draft.boot_and_disks().0.cmdline.as_deref(),
            Some("root=/dev/vda")
        );
        draft.boot.as_mut().unwrap().cmdline = Some("quiet".into());
        assert_eq!(
            draft.boot_and_disks().0.cmdline.as_deref(),
            Some("quiet root=/dev/vda")
        );
        draft.boot.as_mut().unwrap().cmdline = Some("console=hvc0 root=UUID=123".into());
        assert_eq!(
            draft.boot_and_disks().0.cmdline.as_deref(),
            Some("console=hvc0 root=UUID=123")
        );
        assert_eq!(
            ConfigDraft {
                boot: Some(boot()),
                ..Default::default()
            }
            .boot_and_disks()
            .0
            .cmdline,
            None
        );
    }

    struct TestFiles {
        console: std::path::PathBuf,
        disk: std::path::PathBuf,
        snapshots: std::path::PathBuf,
    }
    impl Drop for TestFiles {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.console);
            let _ = std::fs::remove_file(&self.disk);
            let _ = std::fs::remove_dir_all(&self.snapshots);
        }
    }

    fn parked_fixture() -> (ProcessContext, Vm<state::Pausing>, TestFiles) {
        use std::sync::atomic::{AtomicU64, Ordering};

        use crate::memory::GpaLedger;
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let base = std::env::temp_dir().join(format!(
            "dragonball-lifecycle-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let files = TestFiles {
            console: base.with_extension("sock"),
            disk: base.with_extension("raw"),
            snapshots: base.with_extension("snapshots"),
        };
        std::fs::create_dir(&files.snapshots).unwrap();
        std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&files.disk)
            .unwrap()
            .set_len(4096)
            .unwrap();
        let ctx = ProcessContext {
            id: "device-failure-test".into(),
            version: "test".into(),
            kvm_ctx: crate::KvmContext {
                fd: kvm_ioctls::Kvm::new().unwrap(),
            },
            update_logger: |_| Ok(()),
        };
        let spec = VmSpec {
            vcpus: NonZeroU32::new(2).unwrap(),
            ram: RamSize::from_mib(16).unwrap(),
            console: ConsoleConfig::Unix(files.console.clone()),
            boot: boot(),
            disks: vec![DiskConfig {
                path: files.disk.clone(),
                ..disk("root", true)
            }],
        };
        let vm_fd = create_vm(&ctx).unwrap();
        let map = AddressMap::plan(
            &MapRequest { boot_ram: spec.ram },
            physical_bits(&ctx).unwrap(),
        )
        .unwrap();
        let layout = MemoryLayout::boot(&map);
        let memory = GuestMemory::realize(
            &vm_fd,
            map.clone(),
            GpaLedger::default(),
            &layout,
            &Backing::AnonymousPrivate,
        )
        .unwrap();
        let devices = Devices::new(&spec, &vm_fd, memory.view(), &map).unwrap();
        let mut fds = Vec::new();
        for id in 0..2 {
            let fd = vm_fd.create_vcpu(u64::from(id)).unwrap();
            crate::boot::configure_vcpu(&fd, id, &ctx.kvm_ctx, 0x10_0000, 0x6000).unwrap();
            fds.push((VcpuId(id), fd));
        }
        let caps = StateCapabilities::discover(&ctx.kvm_ctx.fd).unwrap();
        let vcpus = spawn_vcpus(fds, &devices, &caps).unwrap();
        // These real workers are initially parked and never execute the dummy entry.
        assert_eq!(vcpus.records().unwrap().len(), 2);
        let vm = Vm {
            vcpus,
            devices,
            vm_fd,
            memory,
            spec,
            restored_disks: None,
            timers: Timers::InPlace,
            _state: PhantomData,
        };
        (ctx, vm, files)
    }

    #[test]
    fn freeze_flush_failure_replies_error_but_retains_a_quiescent_paused_vm() {
        let (_ctx, mut vm, _files) = parked_fixture();
        vm.devices.flush_failure = Some(crate::devices::DeviceId::Block("root".into()));
        let tally = PauseTally::new(vm.vcpus.ids());
        let machine = Machine::Pausing {
            vm,
            tally,
            waiters: vec![RequestId(1), RequestId(2)],
        };
        let (machine, replies) = machine.report(VcpuId(0), VcpuReport::Parked);
        assert_eq!(machine.phase(), Phase::Pausing);
        assert!(replies.is_empty());
        let (machine, replies) = machine.report(VcpuId(1), VcpuReport::Parked);
        assert_eq!(machine.phase(), Phase::Paused);
        assert_eq!(replies.len(), 2);
        assert!(replies.iter().all(|(_, reply)| reply.is_err()));
        let Machine::Paused(mut vm) = machine else {
            unreachable!()
        };
        assert_eq!(vm.vcpus.records().unwrap().len(), 2);
        assert!(vm.devices.record().is_err());
        vm.devices.flush_failure = None;
        assert!(
            vm.devices.record().is_ok(),
            "quiescence survives a failed flush"
        );
    }

    #[test]
    fn thaw_failure_keeps_all_devices_and_vcpus_paused_without_fabricating_faults() {
        let (ctx, mut vm, _files) = parked_fixture();
        vm.devices.pause().unwrap();
        let saved = vm.devices.record().unwrap();
        // Fail the last worker, after the console has passed preflight.
        vm.devices.exit_worker_for_test(1);
        let machine = Machine::Paused(vm.cast::<state::Paused>());
        let (machine, replies) = machine.step(Input::Op(RequestId(1), Op::Resume), &ctx);
        assert_eq!(machine.phase(), Phase::Paused);
        assert_eq!(replies.len(), 1);
        assert!(replies[0].1.is_err());
        let Machine::Paused(vm) = machine else {
            unreachable!()
        };
        assert_eq!(vm.vcpus.records().unwrap().len(), 2);
        assert_eq!(vm.devices.record().unwrap(), saved);
    }

    fn set_timer_register(record: &mut VcpuRecord, offset: usize, value: u32) {
        for (slot, byte) in record.lapic.regs[offset..offset + 4]
            .iter_mut()
            .zip(value.to_le_bytes())
        {
            *slot = byte as i8;
        }
    }

    fn timer_register(record: &VcpuRecord, offset: usize) -> u32 {
        u32::from_le_bytes(std::array::from_fn(|i| record.lapic.regs[offset + i] as u8))
    }

    #[test]
    fn kvm_restored_paused_resave_retains_deferred_count_and_pit_obligations() -> Result<()> {
        let (ctx, mut vm, files) = parked_fixture();
        vm.devices.pause()?;
        let mut record = vm.vcpus.records()?.remove(0);
        set_timer_register(&mut record, 0x320, 0x40);
        set_timer_register(&mut record, 0x380, 4_000_000_000);
        set_timer_register(&mut record, 0x390, 4_000_000_000);
        let timer = crate::vcpu::LapicTimer::from_record(&record)?;
        vm.vcpus.handles[&VcpuId(0)].arm_timer(timer)?;
        let mut pit = vm.vm_fd.get_pit2()?;
        pit.flags = 0;
        pit.channels[0].mode = 3;
        pit.channels[0].count = 60_000;
        vm.vm_fd.set_pit2(&pit)?;
        let first = api::lifecycle::SnapshotConfig {
            path: files.snapshots.join("first"),
        };
        let second = api::lifecycle::SnapshotConfig {
            path: files.snapshots.join("second"),
        };
        let mut source = vm.cast::<state::Paused>();
        source.save_snapshot(&first, &ctx)?;
        assert_eq!(source.vm_fd.get_pit2()?.flags, 0);
        assert!(matches!(source.timers, Timers::InPlace));
        let manifest: crate::snapshot::Manifest =
            serde_json::from_reader(std::fs::File::open(first.path.join("manifest.json"))?)?;
        let original_timer = crate::vcpu::LapicTimer::from_record(&manifest.vcpus[0])?;
        drop(source);
        let mut restored = crate::snapshot::restore(&first, &ctx)?;
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert!(
            restored
                .vcpus
                .records()?
                .iter()
                .all(|record| timer_register(record, 0x380) == 0)
        );
        assert_ne!(
            restored.vm_fd.get_pit2()?.flags & kvm_bindings::KVM_PIT_FLAGS_HPET_LEGACY,
            0
        );
        restored.save_snapshot(&second, &ctx)?;
        let manifest: crate::snapshot::Manifest =
            serde_json::from_reader(std::fs::File::open(second.path.join("manifest.json"))?)?;
        assert_eq!(
            crate::vcpu::LapicTimer::from_record(&manifest.vcpus[0])?,
            original_timer
        );
        assert_eq!(manifest.pit.flags, 0);
        assert_eq!(manifest.pit.channels[0].mode, 3);
        restored.thaw_devices()?;
        assert!(matches!(restored.timers, Timers::InPlace));
        assert!(timer_register(&restored.vcpus.records()?[0], 0x380) > 0);
        assert_eq!(restored.vm_fd.get_pit2()?.flags, 0);
        Ok(())
    }

    #[test]
    fn kvm_partial_timer_arm_failure_keeps_retry_ownership_and_devices_paused() -> Result<()> {
        let (_ctx, mut vm, _files) = parked_fixture();
        vm.devices.pause()?;
        let saved_devices = vm.devices.record()?;
        let mut records = vm.vcpus.records()?;
        set_timer_register(&mut records[0], 0x320, 0x40);
        set_timer_register(&mut records[0], 0x380, 4_000_000_000);
        set_timer_register(&mut records[0], 0x390, 4_000_000_000);
        set_timer_register(&mut records[1], 0x320, 0x40 | (2 << 17));
        for entry in &mut records[1].msrs {
            if entry.index == 0x10 {
                entry.data = 0;
            }
            if entry.index == 0x6e0 {
                entry.data = u64::MAX;
            }
        }
        let mut pit = vm.vm_fd.get_pit2()?;
        pit.channels[0].mode = 0xff;
        vm.timers = Timers::Deferred {
            pit,
            lapics: records
                .iter()
                .map(|record| Ok((record.id, crate::vcpu::LapicTimer::from_record(record)?)))
                .collect::<Result<_>>()?,
        };
        let mut vm = vm.cast::<state::Paused>();
        for _ in 0..2 {
            let error = vm.thaw_devices().unwrap_err();
            assert!(format!("{error:#}").contains("TSC deadline overflow"));
            let paused_devices = vm.devices.record()?;
            assert_eq!(paused_devices.devices, saved_devices.devices);
            assert_eq!(paused_devices, vm.devices.record()?);
            let Timers::Deferred { lapics, .. } = &vm.timers else {
                panic!("lost retry capability")
            };
            assert_eq!(lapics.keys().copied().collect::<Vec<_>>(), [VcpuId(1)]);
            assert_eq!(vm.vcpus.records()?.len(), 2);
        }
        for entry in &mut records[1].msrs {
            if entry.index == 0x6e0 {
                entry.data = 0;
            }
        }
        let Timers::Deferred { lapics, .. } = &mut vm.timers else {
            unreachable!()
        };
        lapics.insert(
            VcpuId(1),
            crate::vcpu::LapicTimer::from_record(&records[1])?,
        );
        vm.thaw_devices()?;
        assert!(matches!(vm.timers, Timers::InPlace));
        Ok(())
    }

    #[test]
    fn kvm_save_rejection_does_not_leave_source_pit_stopped() -> Result<()> {
        let (ctx, mut vm, files) = parked_fixture();
        vm.devices.pause()?;
        let mut record = vm.vcpus.records()?.remove(0);
        set_timer_register(&mut record, 0x320, 0x40);
        set_timer_register(&mut record, 0x380, 1);
        set_timer_register(&mut record, 0x390, 1);
        vm.vcpus.handles[&VcpuId(0)].arm_timer(crate::vcpu::LapicTimer::from_record(&record)?)?;
        std::thread::sleep(std::time::Duration::from_millis(10));
        let mut pit = vm.vm_fd.get_pit2()?;
        pit.flags = 0;
        pit.channels[0].mode = 3;
        pit.channels[0].count = 60_000;
        vm.vm_fd.set_pit2(&pit)?;
        let mut vm = vm.cast::<state::Paused>();
        let config = api::lifecycle::SnapshotConfig {
            path: files.snapshots.join("rejected"),
        };
        let error = vm.save_snapshot(&config, &ctx).unwrap_err();
        assert!(format!("{error:#}").contains("ambiguous LAPIC count one-shot"));
        assert!(!config.path.exists());
        assert_eq!(vm.vm_fd.get_pit2()?.flags, 0);
        assert!(matches!(vm.timers, Timers::InPlace));
        assert_eq!(vm.vcpus.records()?.len(), 2);
        vm.thaw_devices()?;
        Ok(())
    }

    #[test]
    fn lifecycle_io_delegates_pm_and_consumes_keyboard_cf9_and_s5_effects() {
        let (_ctx, mut vm, _files) = parked_fixture();
        vm.devices.pause().unwrap();
        let bus = vm.devices.io_bus();
        assert_eq!(
            dispatch_io(&bus, IoExit::PioWrite(0x602, &[0x34, 0x12])).unwrap(),
            None
        );
        let mut events = [0; 4];
        assert_eq!(
            dispatch_io(&bus, IoExit::PioRead(0x600, &mut events)).unwrap(),
            None
        );
        assert_eq!(events, [0, 0, 0x34, 0x12]);
        let mut timer = [0; 4];
        dispatch_io(&bus, IoExit::PioRead(0x608, &mut timer)).unwrap();
        assert_eq!(
            u32::from_le_bytes(timer),
            vm.devices.record().unwrap().pm.ticks
        );
        assert_eq!(
            dispatch_io(&bus, IoExit::PioWrite(0x64, &[0xfe])).unwrap(),
            Some(StopReason::GuestReset)
        );
        assert_eq!(
            dispatch_io(&bus, IoExit::PioWrite(0xcf9, &[6])).unwrap(),
            Some(StopReason::GuestReset)
        );
        let mut reset = [0];
        dispatch_io(&bus, IoExit::PioRead(0xcf9, &mut reset)).unwrap();
        assert_eq!(reset, [6]);
        assert_eq!(
            dispatch_io(&bus, IoExit::PioWrite(0x605, &[0x34])).unwrap(),
            Some(StopReason::GuestPowerOff)
        );
        assert_eq!(vm.devices.record().unwrap().pm.control, 0x3401);
        assert_eq!(bus.take_effect().unwrap(), None);
    }
}

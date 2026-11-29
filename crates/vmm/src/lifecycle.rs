mod decision;
mod runtime;
mod transfer;

use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroU32;

use anyhow::{Context, Result, ensure};
use api::ApiResult;
use api::boot::BootConfig;
use api::disk::DiskConfig;
use api::machine::ConsoleConfig;
pub use decision::*;
use kvm_ioctls::Cap;
pub(crate) use runtime::{LoopControl, Runtime, RuntimeEvent, Vmm};
use tokio::sync::mpsc;

use crate::ProcessContext;
use crate::boot::BootPlan;
use crate::devices::{DeviceStopHandle, Devices};
use crate::memory::{
    AddressMap, Backing, GuestMemory, MapRequest, MemoryLayout, PhysBits, RamSize,
};
use crate::snapshot::{RestoredDisks, Timers};
use crate::vcpu::{IoExit, StateCapabilities, VcpuHandle, VcpuRecord, VcpuStopHandle};

pub type VmmExitStatus = Result<()>;
pub type Replies = Vec<(RequestId, ApiResult<()>)>;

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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MachineId(pub u64);
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct OperationEpoch(pub u64);

pub(crate) struct FreshExecutionPermit {
    machine: MachineId,
}

pub(crate) struct AllParked {
    machine: MachineId,
    epoch: OperationEpoch,
}
pub(crate) struct AllQuiesced {
    parked: AllParked,
}
pub(crate) struct AllExited {
    machine: MachineId,
    epoch: OperationEpoch,
}

pub(crate) mod state {
    pub struct Running;
    pub struct Paused {
        pub(super) proof: super::AllQuiesced,
    }
    pub struct Leased {
        pub(super) paused: Paused,
        pub(super) epoch: super::OperationEpoch,
    }
}

pub(crate) struct Vcpus {
    pub(crate) handles: BTreeMap<VcpuId, VcpuHandle>,
    pub(crate) reports: Option<mpsc::UnboundedReceiver<(VcpuId, VcpuReport)>>,
}
impl Vcpus {
    pub(crate) fn records(&self) -> Result<Vec<VcpuRecord>> {
        self.handles.values().map(VcpuHandle::record).collect()
    }
    fn confirm_parked(&self, machine: MachineId, epoch: OperationEpoch) -> Result<AllParked> {
        for handle in self.handles.values() {
            handle.park();
        }
        for handle in self.handles.values() {
            handle.wait_parked()?;
        }
        Ok(AllParked { machine, epoch })
    }
}
impl Drop for Vcpus {
    fn drop(&mut self) {
        for handle in self.handles.values() {
            handle.exit();
        }
    }
}

struct PanicRetention {
    epoch: std::sync::atomic::AtomicU64,
    active: std::sync::atomic::AtomicBool,
    sender: mpsc::UnboundedSender<runtime::RetainedScene>,
}
struct AbandonedResources {
    owner: Box<ResourceSet>,
    retention: Option<std::sync::Arc<PanicRetention>>,
}
pub(crate) struct Resources {
    owner: Option<Box<ResourceSet>>,
    abandoned: std::sync::mpsc::Sender<AbandonedResources>,
    retention: Option<std::sync::Arc<PanicRetention>>,
}
impl std::ops::Deref for Resources {
    type Target = ResourceSet;
    fn deref(&self) -> &Self::Target {
        self.owner.as_ref().expect("live machine resources")
    }
}
impl std::ops::DerefMut for Resources {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.owner.as_mut().expect("live machine resources")
    }
}
impl Drop for Resources {
    fn drop(&mut self) {
        if let Some(owner) = self.owner.take() {
            let retention = self.retention.take().filter(|retention| {
                std::thread::panicking()
                    && retention.active.load(std::sync::atomic::Ordering::Acquire)
            });
            if retention.is_some() {
                owner.stop_handle().request_freeze();
            } else {
                owner.stop_handle().request_stop();
            }
            let _ = self.abandoned.send(AbandonedResources { owner, retention });
        }
    }
}
impl Resources {
    pub(crate) fn new(owner: ResourceSet) -> Result<Self> {
        let owner = Box::new(owner);
        let (abandoned, receiver) = std::sync::mpsc::channel::<AbandonedResources>();
        match std::thread::Builder::new()
            .name("machine-reclaimer".into())
            .spawn(move || {
                if let Ok(abandoned) = receiver.recv() {
                    if let Some(retention) = abandoned.retention {
                        let epoch = OperationEpoch(
                            retention.epoch.load(std::sync::atomic::Ordering::Acquire),
                        );
                        if let Ok(mut resources) = Resources::new(*abandoned.owner) {
                            resources.retention = Some(retention.clone());
                            if let Err(scene) = retention
                                .sender
                                .send(runtime::RetainedScene { epoch, resources })
                            {
                                scene.0.resources.reclaim(epoch);
                            }
                        }
                    } else {
                        let (facts, _) = abandoned.owner.reclaim(OperationEpoch(0));
                        logger::error_unlimited!("abandoned machine reclaimed: {facts:?}");
                    }
                }
            }) {
            Ok(thread) => {
                drop(thread);
                Ok(Self {
                    owner: Some(owner),
                    abandoned,
                    retention: None,
                })
            }
            Err(error) => {
                owner.reclaim(OperationEpoch(0));
                Err(error.into())
            }
        }
    }
    pub(crate) fn retain_panics(&mut self, sender: mpsc::UnboundedSender<runtime::RetainedScene>) {
        self.retention = Some(std::sync::Arc::new(PanicRetention {
            epoch: std::sync::atomic::AtomicU64::new(0),
            active: std::sync::atomic::AtomicBool::new(true),
            sender,
        }));
    }
    pub(crate) fn set_task_epoch(&self, epoch: OperationEpoch) {
        if let Some(retention) = &self.retention {
            retention
                .epoch
                .store(epoch.0, std::sync::atomic::Ordering::Release);
        }
    }
    pub(crate) fn stop_handle(&self) -> StopHandles {
        let mut handle = self.deref_owner().stop_handle();
        handle.retention = self.retention.clone();
        handle
    }
    fn deref_owner(&self) -> &ResourceSet {
        self.owner.as_ref().expect("live machine resources")
    }
    pub(crate) fn into_parts(mut self) -> ResourceSet {
        *self.owner.take().expect("live machine resources")
    }
    pub(crate) fn reclaim(self, epoch: OperationEpoch) -> (ExitFacts, Option<AllExited>) {
        self.into_parts().reclaim(epoch)
    }
}
pub(crate) struct ResourceSet {
    pub(crate) id: MachineId,
    pub(crate) vcpus: Vcpus,
    pub(crate) devices: Devices,
    pub(crate) vm_fd: kvm_ioctls::VmFd,
    pub(crate) memory: GuestMemory,
    pub(crate) spec: VmSpec,
    pub(crate) restored_disks: Option<RestoredDisks>,
    pub(crate) timers: Timers,
}

pub(crate) struct Machine<S> {
    pub(crate) resources: Resources,
    state: S,
}
impl<S> Machine<S> {
    pub(crate) fn into_resources(self) -> Resources {
        self.resources
    }
    pub(crate) fn stop_handle(&self) -> StopHandles {
        self.resources.stop_handle()
    }
}

#[derive(Clone)]
pub(crate) struct StopHandles {
    pub(crate) vcpus: BTreeMap<VcpuId, VcpuStopHandle>,
    devices: DeviceStopHandle,
    retention: Option<std::sync::Arc<PanicRetention>>,
    pub(crate) members: BTreeSet<ResourceId>,
}
impl StopHandles {
    pub(crate) fn request_stop(&self) {
        if let Some(retention) = &self.retention {
            retention
                .active
                .store(false, std::sync::atomic::Ordering::Release);
        }
        for handle in self.vcpus.values() {
            handle.exit();
        }
        self.devices.request_stop();
    }
    pub(crate) fn request_freeze(&self) {
        for handle in self.vcpus.values() {
            handle.freeze();
        }
        self.devices.request_freeze();
    }
}
impl ResourceSet {
    pub(crate) fn stop_handle(&self) -> StopHandles {
        StopHandles {
            vcpus: self
                .vcpus
                .handles
                .iter()
                .map(|(id, handle)| (*id, handle.stop_handle()))
                .collect(),
            devices: self.devices.stop_handle(),
            retention: None,
            members: self
                .vcpus
                .handles
                .keys()
                .copied()
                .map(ResourceId::Vcpu)
                .chain(std::iter::once(ResourceId::Pit))
                .chain(std::iter::once(ResourceId::Device("console".into())))
                .chain(
                    self.spec
                        .disks
                        .iter()
                        .map(|disk| ResourceId::Device(format!("block:{}", disk.id))),
                )
                .collect(),
        }
    }
}
impl Resources {
    pub(crate) fn quiesce(
        mut self,
        epoch: OperationEpoch,
    ) -> Result<(Machine<state::Paused>, Result<()>), (Self, anyhow::Error)> {
        let parked = match self.vcpus.confirm_parked(self.id, epoch) {
            Ok(proof) => proof,
            Err(error) => return Err((self, error)),
        };
        let result = self.devices.pause();
        let proof = AllQuiesced { parked };
        Ok((
            Machine {
                resources: self,
                state: state::Paused { proof },
            },
            result,
        ))
    }
}
impl ResourceSet {
    pub(crate) fn reclaim(self, epoch: OperationEpoch) -> (ExitFacts, Option<AllExited>) {
        self.stop_handle().request_stop();
        let ResourceSet {
            id,
            mut vcpus,
            devices,
            vm_fd,
            memory,
            restored_disks,
            ..
        } = self;
        let mut facts = ExitFacts::default();
        let mut joined = true;
        for (vcpu, handle) in std::mem::take(&mut vcpus.handles) {
            let _finished_hint = handle.is_finished();
            if let Err(error) = handle.join() {
                joined = false;
                facts.faults.insert(FaultFact::Worker {
                    id: format!("vcpu:{}", vcpu.0),
                    message: format!("{error:#}"),
                });
            }
        }
        drop(vcpus);
        let report = devices.stop();
        for (id, message) in report.errors {
            joined = false;
            facts.faults.insert(FaultFact::Backend { id, message });
        }
        // Private disk cleanup is owned separately and runs only after backend fds close.
        if let Some(disks) = restored_disks
            && let Err(error) = disks.finish()
        {
            joined = false;
            facts.faults.insert(FaultFact::Backend {
                id: "restored-disks".into(),
                message: format!("{error:#}"),
            });
        }
        let report = memory.reclaim();
        for error in report.errors {
            joined = false;
            facts.faults.insert(FaultFact::Backend {
                id: format!("memory:{:?}:slot:{:?}", error.region, error.slot),
                message: error.message,
            });
        }
        drop(vm_fd);
        let proof = joined.then_some(AllExited { machine: id, epoch });
        (facts, proof)
    }
}
impl Machine<state::Paused> {
    pub(crate) fn verify_quiescence(&self) -> Result<()> {
        ensure!(
            self.state.proof.parked.machine == self.resources.id,
            "quiescence proof belongs to another machine"
        );
        Ok(())
    }
    pub(crate) fn epoch(&self) -> OperationEpoch {
        self.state.proof.parked.epoch
    }
    pub(crate) fn begin_snapshot(self, epoch: OperationEpoch) -> Machine<state::Leased> {
        Machine {
            resources: self.resources,
            state: state::Leased {
                paused: self.state,
                epoch,
            },
        }
    }
    pub(crate) fn resume(mut self) -> Result<Machine<state::Running>, (Self, anyhow::Error)> {
        let resources: &mut ResourceSet = &mut self.resources;
        let result = resources
            .timers
            .arm_lapics(&resources.vcpus)
            .and_then(|()| resources.devices.resume());
        if let Err(error) = result {
            return Err((self, error));
        }
        for handle in self.resources.vcpus.handles.values() {
            handle.run();
        }
        Ok(Machine {
            resources: self.resources,
            state: state::Running,
        })
    }
    pub(crate) fn from_fresh(
        resources: Resources,
        permit: FreshExecutionPermit,
        epoch: OperationEpoch,
    ) -> Result<Self> {
        ensure!(
            permit.machine == resources.id,
            "fresh VM execution permit identity mismatch"
        );
        match resources.quiesce(epoch) {
            Ok((machine, Ok(()))) => Ok(machine),
            Ok((machine, Err(error))) => {
                machine.into_resources().reclaim(epoch);
                Err(error)
            }
            Err((resources, error)) => {
                resources.reclaim(epoch);
                Err(error)
            }
        }
    }
}
impl Machine<state::Leased> {
    pub(crate) fn finish_snapshot(
        self,
        proof: crate::snapshot::SnapshotLeaseEnded,
    ) -> Result<Machine<state::Paused>, (Resources, anyhow::Error)> {
        if !proof.matches(self.resources.id, self.state.epoch) {
            return Err((
                self.resources,
                anyhow::anyhow!("snapshot completion belongs to another lease"),
            ));
        }
        Ok(Machine {
            resources: self.resources,
            state: self.state.paused,
        })
    }
}
impl AllExited {
    pub(crate) fn matches(&self, machine: MachineId, epoch: OperationEpoch) -> bool {
        self.machine == machine && self.epoch == epoch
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
    Ok(vm)
}
pub(crate) fn create_fresh_vm(
    ctx: &ProcessContext,
    id: MachineId,
) -> Result<(kvm_ioctls::VmFd, FreshExecutionPermit)> {
    Ok((create_vm(ctx)?, FreshExecutionPermit { machine: id }))
}

pub(crate) fn spawn_vcpus(
    fds: Vec<(VcpuId, kvm_ioctls::VcpuFd)>,
    devices: &Devices,
    caps: &StateCapabilities,
) -> Result<Vcpus> {
    let (tx, reports) = mpsc::unbounded_channel();
    let mut vcpus = Vcpus {
        handles: BTreeMap::new(),
        reports: Some(reports),
    };
    for (id, fd) in fds {
        let bus = devices.io_bus();
        match VcpuHandle::spawn(id, fd, caps.clone(), tx.clone(), move |exit| {
            dispatch_io(&bus, exit)
        }) {
            Ok(worker) => {
                vcpus.handles.insert(id, worker);
            }
            Err(error) => {
                for handle in vcpus.handles.values() {
                    handle.exit();
                }
                for (_, handle) in std::mem::take(&mut vcpus.handles) {
                    let _ = handle.join();
                }
                return Err(error);
            }
        }
    }
    Ok(vcpus)
}
fn dispatch_io(bus: &crate::devices::IoBus, exit: IoExit<'_>) -> Result<Option<GuestExitEvent>> {
    match exit {
        IoExit::PioRead(port, data) => bus.pio_read(port, data)?,
        IoExit::PioWrite(port, data) => bus.pio_write(port, data)?,
        IoExit::MmioRead(address, data) => bus.mmio_read(address, data)?,
        IoExit::MmioWrite(address, data) => bus.mmio_write(address, data)?,
    }
    Ok(bus.take_effect()?.map(|effect| match effect {
        crate::devices::BusEffect::Reset => GuestExitEvent::Reset,
        crate::devices::BusEffect::PowerOff => GuestExitEvent::PowerOff,
    }))
}
pub(crate) fn build(
    spec: &VmSpec,
    ctx: &ProcessContext,
    id: MachineId,
    epoch: OperationEpoch,
) -> Result<Machine<state::Paused>> {
    ensure!(
        spec.vcpus.get() <= crate::acpi::MAX_VCPUS
            && spec.vcpus.get() as usize <= ctx.kvm_ctx.fd.get_max_vcpus(),
        "unsupported vCPU count"
    );
    let map = AddressMap::plan(&MapRequest { boot_ram: spec.ram }, physical_bits(ctx)?)
        .map_err(|error| anyhow::anyhow!("address map: {error:?}"))?;
    let layout = MemoryLayout::boot(&map);
    let boot = BootPlan::prepare(&spec.boot, spec.vcpus.get(), &map, &layout)?;
    let (vm_fd, permit) = create_fresh_vm(ctx, id)?;
    let memory = GuestMemory::realize(
        &vm_fd,
        map.clone(),
        boot.ledger().clone(),
        &layout,
        &Backing::AnonymousPrivate,
    )?;
    boot.load(&memory.view())?;
    let devices = Devices::new_paused(spec, &vm_fd, memory.view(), &map)?;
    let result = (|| -> Result<Vcpus> {
        let mut fds = Vec::new();
        for id in 0..spec.vcpus.get() {
            let fd = vm_fd.create_vcpu(u64::from(id))?;
            crate::boot::configure_vcpu(
                &fd,
                id,
                &ctx.kvm_ctx,
                boot.pvh_entry(),
                boot.start_info(),
            )?;
            fds.push((VcpuId(id), fd));
        }
        spawn_vcpus(
            fds,
            &devices,
            &StateCapabilities::discover(&ctx.kvm_ctx.fd)?,
        )
    })();
    match result {
        Ok(vcpus) => Machine::from_fresh(
            Resources::new(ResourceSet {
                id,
                vcpus,
                devices,
                vm_fd,
                memory,
                spec: spec.clone(),
                restored_disks: None,
                timers: Timers::InPlace,
            })?,
            permit,
            epoch,
        ),
        Err(error) => {
            devices.stop();
            let _ = memory.reclaim();
            drop(vm_fd);
            Err(error)
        }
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
        assert_eq!(
            draft.boot_and_disks().0.cmdline.as_deref(),
            Some("console=hvc0 root=/dev/vda")
        );
        assert_eq!(draft.boot_and_disks().1[0].id, "root");
        draft.boot.as_mut().unwrap().cmdline = Some("quiet root=UUID=123".into());
        assert_eq!(
            draft.boot_and_disks().0.cmdline.as_deref(),
            Some("quiet root=UUID=123")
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
    struct TestMachine(Option<Machine<state::Paused>>);
    impl std::ops::Deref for TestMachine {
        type Target = Machine<state::Paused>;
        fn deref(&self) -> &Self::Target {
            self.0.as_ref().unwrap()
        }
    }
    impl std::ops::DerefMut for TestMachine {
        fn deref_mut(&mut self) -> &mut Self::Target {
            self.0.as_mut().unwrap()
        }
    }
    impl Drop for TestMachine {
        fn drop(&mut self) {
            if let Some(machine) = self.0.take() {
                machine.into_resources().reclaim(OperationEpoch(1));
            }
        }
    }
    impl TestMachine {
        fn save_snapshot(
            &mut self,
            config: &api::lifecycle::SnapshotConfig,
            ctx: &ProcessContext,
        ) -> Result<()> {
            let epoch = OperationEpoch(self.epoch().0 + 1);
            let machine = self.0.take().unwrap();
            let (machine, record, lease) =
                match crate::snapshot::prepare(machine, config, ctx, epoch) {
                    Ok(prepared) => prepared,
                    Err((machine, error)) => {
                        self.0 = Some(machine);
                        return Err(error);
                    }
                };
            let (result, proof) =
                crate::snapshot::write(record, lease, &std::sync::atomic::AtomicBool::new(true));
            match machine.finish_snapshot(proof) {
                Ok(machine) => self.0 = Some(machine),
                Err((resources, error)) => {
                    resources.reclaim(epoch);
                    return Err(error);
                }
            }
            result
        }
        fn thaw_devices(&mut self) -> Result<()> {
            let vm: &mut ResourceSet = &mut self.resources;
            vm.timers.arm_lapics(&vm.vcpus)?;
            vm.devices.resume()
        }
    }
    fn parked_fixture() -> (ProcessContext, TestMachine, TestFiles) {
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
        let (vm_fd, permit) = create_fresh_vm(&ctx, MachineId(1)).unwrap();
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
        let devices = Devices::new_paused(&spec, &vm_fd, memory.view(), &map).unwrap();
        let mut fds = Vec::new();
        for id in 0..2 {
            let fd = vm_fd.create_vcpu(u64::from(id)).unwrap();
            crate::boot::configure_vcpu(&fd, id, &ctx.kvm_ctx, 0x10_0000, 0x6000).unwrap();
            fds.push((VcpuId(id), fd));
        }
        let caps = StateCapabilities::discover(&ctx.kvm_ctx.fd).unwrap();
        let vcpus = spawn_vcpus(fds, &devices, &caps).unwrap();
        let resources = Resources::new(ResourceSet {
            id: MachineId(1),
            vcpus,
            devices,
            vm_fd,
            memory,
            spec,
            restored_disks: None,
            timers: Timers::InPlace,
        })
        .unwrap();
        let machine = Machine::from_fresh(resources, permit, OperationEpoch(0)).unwrap();
        (ctx, TestMachine(Some(machine)), files)
    }
    #[test]
    fn freeze_flush_failure_replies_error_but_retains_a_quiescent_paused_vm() {
        let (_ctx, mut machine, _files) = parked_fixture();
        machine.resources.devices.flush_failure =
            Some(crate::devices::DeviceId::Block("root".into()));
        let resources = machine.0.take().unwrap().into_resources();
        let (paused, result) = resources
            .quiesce(OperationEpoch(1))
            .unwrap_or_else(|(_, error)| panic!("{error:#}"));
        assert!(result.is_err());
        machine.0 = Some(paused);
        assert_eq!(machine.resources.vcpus.records().unwrap().len(), 2);
        assert!(machine.resources.devices.record().is_err());
        machine.resources.devices.flush_failure = None;
        assert!(machine.resources.devices.record().is_ok());
    }
    #[test]
    fn thaw_failure_keeps_all_devices_and_vcpus_paused_without_fabricating_faults() {
        let (_ctx, mut machine, _files) = parked_fixture();
        let saved = machine.resources.devices.record().unwrap();
        machine.resources.devices.exit_worker_for_test(1);
        assert!(machine.thaw_devices().is_err());
        assert_eq!(machine.resources.vcpus.records().unwrap().len(), 2);
        assert_eq!(machine.resources.devices.record().unwrap(), saved);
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
        let (ctx, mut source, files) = parked_fixture();
        let mut record = source.resources.vcpus.records()?.remove(0);
        set_timer_register(&mut record, 0x320, 0x40);
        set_timer_register(&mut record, 0x380, 4_000_000_000);
        set_timer_register(&mut record, 0x390, 4_000_000_000);
        let timer = crate::vcpu::LapicTimer::from_record(&record)?;
        source.resources.vcpus.handles[&VcpuId(0)].arm_timer(timer)?;
        let bus = source.resources.devices.io_bus();
        bus.pio_write(0x43, &[0x36])?;
        for byte in 60_000u16.to_le_bytes() {
            bus.pio_write(0x40, &[byte])?;
        }
        drop(bus);
        let pit = source.resources.devices.record()?.pit;
        let first = api::lifecycle::SnapshotConfig {
            path: files.snapshots.join("first"),
        };
        let second = api::lifecycle::SnapshotConfig {
            path: files.snapshots.join("second"),
        };
        source.save_snapshot(&first, &ctx)?;
        assert_eq!(source.resources.devices.record()?.pit, pit);
        assert!(matches!(source.resources.timers, Timers::InPlace));
        let manifest: crate::snapshot::Manifest =
            serde_json::from_reader(std::fs::File::open(first.path.join("manifest.json"))?)?;
        let original_timer = crate::vcpu::LapicTimer::from_record(&manifest.vcpus[0])?;
        drop(source);
        let mut restored = TestMachine(Some(crate::snapshot::restore(
            &first,
            &ctx,
            MachineId(2),
            OperationEpoch(0),
        )?));
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert!(
            restored
                .resources
                .vcpus
                .records()?
                .iter()
                .all(|record| timer_register(record, 0x380) == 0)
        );
        assert_eq!(restored.resources.devices.record()?.pit, pit);
        restored.save_snapshot(&second, &ctx)?;
        let manifest: crate::snapshot::Manifest =
            serde_json::from_reader(std::fs::File::open(second.path.join("manifest.json"))?)?;
        assert_eq!(
            crate::vcpu::LapicTimer::from_record(&manifest.vcpus[0])?,
            original_timer
        );
        assert_eq!(manifest.devices.pit, pit);
        restored.thaw_devices()?;
        assert!(matches!(restored.resources.timers, Timers::InPlace));
        assert!(timer_register(&restored.resources.vcpus.records()?[0], 0x380) > 0);
        restored.resources.devices.pause()?;
        Ok(())
    }
    #[test]
    fn kvm_partial_timer_arm_failure_keeps_retry_ownership_and_devices_paused() -> Result<()> {
        let (_ctx, mut vm, _files) = parked_fixture();
        let saved_devices = vm.resources.devices.record()?;
        let mut records = vm.resources.vcpus.records()?;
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
        vm.resources.timers = Timers::DeferredLapics {
            lapics: records
                .iter()
                .map(|record| Ok((record.id, crate::vcpu::LapicTimer::from_record(record)?)))
                .collect::<Result<_>>()?,
        };
        for _ in 0..2 {
            let error = vm.thaw_devices().unwrap_err();
            assert!(format!("{error:#}").contains("TSC deadline overflow"));
            let paused_devices = vm.resources.devices.record()?;
            assert_eq!(paused_devices.devices, saved_devices.devices);
            assert_eq!(paused_devices, vm.resources.devices.record()?);
            let Timers::DeferredLapics { lapics } = &vm.resources.timers else {
                panic!("lost retry capability")
            };
            assert_eq!(lapics.keys().copied().collect::<Vec<_>>(), [VcpuId(1)]);
            assert_eq!(vm.resources.vcpus.records()?.len(), 2);
        }
        for entry in &mut records[1].msrs {
            if entry.index == 0x6e0 {
                entry.data = 0;
            }
        }
        let Timers::DeferredLapics { lapics } = &mut vm.resources.timers else {
            unreachable!()
        };
        lapics.insert(
            VcpuId(1),
            crate::vcpu::LapicTimer::from_record(&records[1])?,
        );
        vm.thaw_devices()?;
        assert!(matches!(vm.resources.timers, Timers::InPlace));
        Ok(())
    }
    #[test]
    fn kvm_lapic_save_rejection_does_not_mutate_paused_pit() -> Result<()> {
        let (ctx, mut vm, files) = parked_fixture();
        let mut record = vm.resources.vcpus.records()?.remove(0);
        set_timer_register(&mut record, 0x320, 0x40);
        set_timer_register(&mut record, 0x380, 1);
        set_timer_register(&mut record, 0x390, 1);
        vm.resources.vcpus.handles[&VcpuId(0)]
            .arm_timer(crate::vcpu::LapicTimer::from_record(&record)?)?;
        std::thread::sleep(std::time::Duration::from_millis(10));
        let bus = vm.resources.devices.io_bus();
        bus.pio_write(0x43, &[0x36])?;
        for byte in 60_000u16.to_le_bytes() {
            bus.pio_write(0x40, &[byte])?;
        }
        drop(bus);
        let pit = vm.resources.devices.record()?.pit;
        let config = api::lifecycle::SnapshotConfig {
            path: files.snapshots.join("rejected"),
        };
        let error = vm.save_snapshot(&config, &ctx).unwrap_err();
        assert!(format!("{error:#}").contains("ambiguous LAPIC count one-shot"));
        assert!(!config.path.exists());
        assert_eq!(vm.resources.devices.record()?.pit, pit);
        assert!(matches!(vm.resources.timers, Timers::InPlace));
        assert_eq!(vm.resources.vcpus.records()?.len(), 2);
        vm.thaw_devices()?;
        Ok(())
    }
    #[test]
    fn lifecycle_io_delegates_pm_and_consumes_keyboard_cf9_and_s5_effects() {
        let (_ctx, vm, _files) = parked_fixture();
        let bus = vm.resources.devices.io_bus();
        assert_eq!(
            dispatch_io(&bus, IoExit::PioWrite(0x602, &[0x34, 0x12])).unwrap(),
            None
        );
        let mut events = [0; 4];
        dispatch_io(&bus, IoExit::PioRead(0x600, &mut events)).unwrap();
        assert_eq!(events, [0, 0, 0x34, 0x12]);
        let mut timer = [0; 4];
        dispatch_io(&bus, IoExit::PioRead(0x608, &mut timer)).unwrap();
        assert_eq!(
            u32::from_le_bytes(timer),
            vm.resources.devices.record().unwrap().pm.ticks
        );
        assert_eq!(
            dispatch_io(&bus, IoExit::PioWrite(0x64, &[0xfe])).unwrap(),
            Some(GuestExitEvent::Reset)
        );
        assert_eq!(
            dispatch_io(&bus, IoExit::PioWrite(0xcf9, &[6])).unwrap(),
            Some(GuestExitEvent::Reset)
        );
        let mut reset = [0];
        dispatch_io(&bus, IoExit::PioRead(0xcf9, &mut reset)).unwrap();
        assert_eq!(reset, [6]);
        assert_eq!(
            dispatch_io(&bus, IoExit::PioWrite(0x605, &[0x34])).unwrap(),
            Some(GuestExitEvent::PowerOff)
        );
        assert_eq!(vm.resources.devices.record().unwrap().pm.control, 0x3401);
        assert_eq!(bus.take_effect().unwrap(), None);
    }
}

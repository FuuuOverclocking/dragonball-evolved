//! Local snapshot format and side-effect shell.
//!
//! The manifest records allocations and device/vCPU state. Restore replays
//! these records; it never re-plans memory or reloads the kernel.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result, anyhow, bail, ensure};
use api::lifecycle::SnapshotConfig;
use kvm_bindings::{
    KVM_IRQCHIP_IOAPIC, KVM_IRQCHIP_PIC_MASTER, KVM_IRQCHIP_PIC_SLAVE, KVM_MAX_CPUID_ENTRIES,
    kvm_clock_data, kvm_cpuid_entry2, kvm_irqchip, kvm_pit_state2,
};
use serde::{Deserialize, Serialize};
use vm_memory::{Bytes, GuestAddress};

use crate::ProcessContext;
use crate::devices::{Devices, DevicesRecord};
use crate::lifecycle::{VcpuId, Vcpus, Vm, VmSpec, create_vm, spawn_vcpus, state};
use crate::memory::{
    AddressMap, Backing, GpaLedger, Grant, GuestMemory, MemoryLayout, PhysBits, RamRegion, Window,
};
use crate::vcpu::{LapicTimer, StateCapabilities, VcpuRecord};

pub const FORMAT_VERSION: u32 = 1;
const MANIFEST: &str = "manifest.json";
const RAM: &str = "memory.raw";
const CHUNK: usize = 1 << 20;

/// Host-local copied writable disks. Dropped after device workers and fds.
/// A restored guest never mutates the immutable snapshot directory.
pub struct RestoredDisks {
    directory: PathBuf,
}
impl Drop for RestoredDisks {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.directory);
    }
}
impl RestoredDisks {
    fn new() -> Result<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let directory = std::env::temp_dir().join(format!(
            "dragonball-disks-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::DirBuilder::new().mode(0o700).create(&directory)?;
        Ok(Self { directory })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RamExtent {
    pub region: RamRegion,
    pub file_offset: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum DiskContent {
    /// Mutable content captured after device quiescence and flush. Restore
    /// copies this into a host-local working disk, preserving snapshot contents.
    Captured { file: PathBuf, len: u64 },
    /// Read-only content remains external; identity is checked on restore.
    External {
        len: u64,
        modified_ns: i128,
        dev: u64,
        ino: u64,
    },
}

#[derive(Serialize, Deserialize)]
pub struct HostRecord {
    pub phys_bits: u8,
    pub max_vcpus: usize,
    pub xsave_bytes: usize,
    pub msr_indices: Vec<u32>,
    pub cpuid: Vec<kvm_cpuid_entry2>,
}

#[derive(Serialize, Deserialize)]
pub struct Manifest {
    pub version: u32,
    pub spec: VmSpec,
    pub phys_bits: u8,
    pub windows: Vec<Window>,
    pub grants: Vec<Grant>,
    pub ram: Vec<RamExtent>,
    pub devices: DevicesRecord,
    pub disks: Vec<DiskContent>,
    pub vcpus: Vec<VcpuRecord>,
    pub pic_master: kvm_irqchip,
    pub pic_slave: kvm_irqchip,
    pub ioapic: kvm_irqchip,
    pub pit: kvm_pit_state2,
    pub clock: kvm_clock_data,
    pub host: HostRecord,
}

/// Recorded IDs are identities, not positions or bounds derived from the count.
/// The BSP is first; remaining IDs are unique and ascending in the xAPIC range.
fn validate_vcpu_ids(
    mut ids: impl ExactSizeIterator<Item = VcpuId>,
    recorded_count: usize,
) -> Result<()> {
    ensure!(ids.len() == recorded_count, "vCPU record count mismatch");
    ensure!(
        ids.next() == Some(VcpuId(0)),
        "vCPU records must start with the BSP"
    );
    let mut previous = VcpuId(0);
    for id in ids {
        ensure!(
            id.0 < crate::acpi::MAX_VCPUS,
            "unsupported snapshot APIC id"
        );
        ensure!(
            id.0 > previous.0,
            "vCPU records must have strictly ascending unique IDs"
        );
        previous = id;
    }
    Ok(())
}

/// Pure structural validation independent from the current host.
pub fn validate_manifest(m: &Manifest, ram_file_len: u64) -> Result<()> {
    ensure!(
        m.version == FORMAT_VERSION,
        "unsupported snapshot version {}",
        m.version
    );
    validate_irqchips(&m.pic_master, &m.pic_slave, &m.ioapic)?;
    let draft = crate::lifecycle::ConfigDraft {
        cpus: Some(m.spec.vcpus.get()),
        memory_mib: Some(
            u32::try_from(m.spec.ram.bytes().get() >> 20)
                .context("snapshot RAM size is too large")?,
        ),
        console: Some(m.spec.console.clone()),
        boot: Some(m.spec.boot.clone()),
        disks: m.spec.disks.clone(),
    };
    draft
        .validate()
        .map_err(|errors| anyhow!("invalid recorded VM specification: {errors:?}"))?;
    validate_vcpu_ids(
        m.vcpus.iter().map(|record| record.id),
        m.spec.vcpus.get() as usize,
    )?;
    let mut offset = 0u64;
    for extent in &m.ram {
        ensure!(
            extent.file_offset == offset,
            "RAM extents are not contiguous"
        );
        offset = offset
            .checked_add(extent.region.range.len().get())
            .context("RAM file length overflow")?;
    }
    ensure!(offset == ram_file_len, "RAM file length mismatch");
    ensure!(
        m.disks.len() == m.spec.disks.len(),
        "disk record count mismatch"
    );
    for (record, disk) in m.disks.iter().zip(&m.spec.disks) {
        ensure!(
            matches!(record, DiskContent::External { .. }) == disk.read_only,
            "disk content policy mismatch"
        );
    }
    Ok(())
}

/// Each field must target its own KVM chip, before any restore-side ioctl.
fn validate_irqchips(
    pic_master: &kvm_irqchip,
    pic_slave: &kvm_irqchip,
    ioapic: &kvm_irqchip,
) -> Result<()> {
    ensure!(
        pic_master.chip_id == KVM_IRQCHIP_PIC_MASTER,
        "invalid PIC master chip ID"
    );
    ensure!(
        pic_slave.chip_id == KVM_IRQCHIP_PIC_SLAVE,
        "invalid PIC slave chip ID"
    );
    ensure!(
        ioapic.chip_id == KVM_IRQCHIP_IOAPIC,
        "invalid IOAPIC chip ID"
    );
    Ok(())
}

fn feature_subset(recorded: &[kvm_cpuid_entry2], host: &[kvm_cpuid_entry2]) -> Result<()> {
    for leaf in [(0, 0), (1, 0), (7, 0), (0xd, 1), (0x8000_0001, 0)] {
        let recorded = recorded.iter().find(|e| (e.function, e.index) == leaf);
        let host = host.iter().find(|e| (e.function, e.index) == leaf);
        match (recorded, host) {
            (None, _) => {}
            (Some(_), None) => bail!("host lacks CPUID leaf {leaf:x?}"),
            (Some(r), Some(h)) if leaf.0 == 0 => ensure!(
                (r.ebx, r.ecx, r.edx) == (h.ebx, h.ecx, h.edx),
                "CPU vendor mismatch"
            ),
            (Some(r), Some(h)) => {
                // Only feature bitmaps participate. D.1 EBX is a byte count;
                // D.1 EAX contains features and ECX/EDX contain the XSS bitmap.
                // OSXSAVE and OSPKE reflect guest CR4, not host capabilities.
                // Their underlying XSAVE and PKU features must still be present.
                let (eax_mask, ebx_mask, ecx_mask, edx_mask) = match leaf.0 {
                    1 => {
                        ensure!(
                            r.ecx & (1 << 27) == 0 || r.ecx & (1 << 26) != 0,
                            "guest CPUID OSXSAVE requires XSAVE"
                        );
                        (0, 0, !((1 << 27) | (1 << 31)), u32::MAX)
                    }
                    7 => {
                        ensure!(
                            r.ecx & (1 << 4) == 0 || r.ecx & (1 << 3) != 0,
                            "guest CPUID OSPKE requires PKU"
                        );
                        (0, u32::MAX, !(1 << 4), u32::MAX)
                    }
                    0xd => (u32::MAX, 0, u32::MAX, u32::MAX),
                    0x8000_0001 => (0, 0, u32::MAX, u32::MAX),
                    _ => unreachable!(),
                };
                ensure!(
                    r.eax & eax_mask & !h.eax == 0
                        && r.ebx & ebx_mask & !h.ebx == 0
                        && r.ecx & ecx_mask & !h.ecx == 0
                        && r.edx & edx_mask & !h.edx == 0,
                    "host lacks CPUID features in leaf {leaf:x?}"
                );
            }
        }
    }
    Ok(())
}

/// Supported CPUID carries the CPU identity of the calling host thread.
/// Ignore only those identity bits, retaining model, features and layout.
/// This pure, idempotent projection must never be applied to guest CPUID.
fn canonical_host_cpuid_entry(mut entry: kvm_cpuid_entry2) -> kvm_cpuid_entry2 {
    match (entry.function, entry.index) {
        (1, 0) => entry.ebx &= 0x00ff_ffff,
        (0xb | 0x1f, _) => entry.edx = 0,
        (0x8000_001e, 0) => {
            entry.eax = 0;
            entry.ebx &= 0xffff_ff00;
            entry.ecx &= 0xffff_ff00;
        }
        _ => {}
    }
    entry
}

/// Pure host compatibility law: a snapshot is admitted only if every saved
/// guest-visible capability is available and save-time state sizes match.
pub fn validate_host(m: &Manifest, host: &HostRecord) -> Result<()> {
    ensure!(
        host.phys_bits >= m.phys_bits,
        "host physical address width is too small"
    );
    ensure!(
        host.max_vcpus >= m.vcpus.len(),
        "host vCPU limit is too small"
    );
    ensure!(
        host.xsave_bytes == m.host.xsave_bytes,
        "XSAVE layout mismatch"
    );
    ensure!(
        host.msr_indices == m.host.msr_indices,
        "MSR index set mismatch"
    );
    // Baseline snapshots are deliberately host-local. Exact supported CPUID
    // equality, apart from host CPU identity, checks XSAVE component offsets,
    // model, cache topology and all feature leaves in their recorded order.
    ensure!(
        host.cpuid
            .iter()
            .copied()
            .map(canonical_host_cpuid_entry)
            .eq(m.host.cpuid.iter().copied().map(canonical_host_cpuid_entry)),
        "host CPUID model/layout mismatch"
    );
    for record in &m.vcpus {
        feature_subset(&record.cpuid, &host.cpuid)?;
    }
    Ok(())
}

fn host(ctx: &ProcessContext) -> Result<(HostRecord, StateCapabilities)> {
    let caps = StateCapabilities::discover(&ctx.kvm_ctx.fd)?;
    Ok((
        HostRecord {
            phys_bits: crate::lifecycle::physical_bits(ctx)?.bits(),
            max_vcpus: ctx.kvm_ctx.fd.get_max_vcpus(),
            xsave_bytes: caps.xsave_bytes,
            msr_indices: caps.msr_indices.clone(),
            cpuid: ctx
                .kvm_ctx
                .fd
                .get_supported_cpuid(KVM_MAX_CPUID_ENTRIES)?
                .as_slice()
                .to_vec(),
        },
        caps,
    ))
}

fn irqchip(vm: &kvm_ioctls::VmFd, chip_id: u32) -> Result<kvm_irqchip> {
    let mut chip = kvm_irqchip {
        chip_id,
        ..Default::default()
    };
    vm.get_irqchip(&mut chip)?;
    Ok(chip)
}

fn temp_dir(path: &Path) -> Result<(PathBuf, PathBuf)> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let name = path
        .file_name()
        .context("snapshot path must name a directory")?;
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut temp = std::ffi::OsString::from(".");
    temp.push(name);
    temp.push(format!(
        ".tmp-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    Ok((parent.to_owned(), parent.join(temp)))
}

fn sync_dir(path: &Path) -> Result<()> {
    File::open(path)?.sync_all()?;
    Ok(())
}

fn publish_no_replace(from: &Path, to: &Path) -> Result<()> {
    let from = std::ffi::CString::new(from.as_os_str().as_bytes())?;
    let to = std::ffi::CString::new(to.as_os_str().as_bytes())?;
    // SAFETY: valid NUL-terminated paths. RENAME_NOREPLACE also refuses an
    // existing empty directory, unlike rename(2).
    let rc = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            libc::AT_FDCWD,
            from.as_ptr(),
            libc::AT_FDCWD,
            to.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if rc != 0 {
        return Err(std::io::Error::last_os_error())
            .context("publish snapshot without replacement");
    }
    Ok(())
}

fn new_file(path: &Path) -> Result<File> {
    Ok(OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?)
}

fn external_disk(meta: &fs::Metadata) -> DiskContent {
    DiskContent::External {
        len: meta.len(),
        modified_ns: meta.mtime() as i128 * 1_000_000_000 + meta.mtime_nsec() as i128,
        dev: meta.dev(),
        ino: meta.ino(),
    }
}

fn validate_external_disk(path: &Path, content: &DiskContent) -> Result<()> {
    ensure!(
        *content == external_disk(&fs::metadata(path)?),
        "read-only disk changed"
    );
    Ok(())
}

/// Capture only the inode owned by the paused backend. A cloned File shares
/// its cursor, so reset it for every save; backend requests use positional I/O.
fn capture_disk(mut input: File, destination: &Path) -> Result<u64> {
    input.sync_all()?;
    let meta = input.metadata()?;
    input.seek(SeekFrom::Start(0))?;
    let mut output = new_file(destination)?;
    std::io::copy(&mut input, &mut output)?;
    output.sync_all()?;
    let after = input.metadata()?;
    ensure!(
        output.metadata()?.len() == meta.len()
            && after.len() == meta.len()
            && (after.mtime(), after.mtime_nsec()) == (meta.mtime(), meta.mtime_nsec()),
        "disk changed while captured"
    );
    Ok(meta.len())
}

pub(crate) enum Timers {
    InPlace,
    Deferred {
        pit: kvm_pit_state2,
        lapics: BTreeMap<VcpuId, LapicTimer>,
    },
}

impl Timers {
    pub(crate) fn arm_lapics(&mut self, vcpus: &Vcpus) -> Result<()> {
        if let Self::Deferred { lapics, .. } = self {
            while let Some((&id, &timer)) = lapics.first_key_value() {
                vcpus
                    .handles
                    .get(&id)
                    .context("timer vCPU missing")?
                    .arm_timer(timer)?;
                lapics.remove(&id);
            }
        }
        Ok(())
    }

    pub(crate) fn arm_pit(&mut self, fd: &kvm_ioctls::VmFd) -> Result<()> {
        if let Self::Deferred { pit, lapics } = self {
            ensure!(lapics.is_empty(), "restart LAPIC timers before PIT");
            install_pit(fd, pit).context("restart deferred PIT")?;
            *self = Self::InPlace;
        }
        Ok(())
    }

    fn overlay(&self, records: &mut [VcpuRecord]) -> Result<()> {
        if let Self::Deferred { lapics, .. } = self {
            for record in records {
                if let Some(timer) = lapics.get(&record.id) {
                    timer.overlay(record)?;
                }
            }
        }
        Ok(())
    }
}

fn validate_pit(pit: &kvm_pit_state2) -> Result<()> {
    ensure!(
        pit.flags & kvm_bindings::KVM_PIT_FLAGS_HPET_LEGACY != 0
            || matches!(pit.channels[0].mode, 2 | 3 | 0xff),
        "ambiguous PIT one-shot or unsupported mode: KVM_PIT_STATE2 does not export whether its IRQ obligation has completed (mode={}, count={}, flags={:#x})",
        pit.channels[0].mode,
        pit.channels[0].count,
        pit.flags
    );
    Ok(())
}

fn stop_pit(fd: &kvm_ioctls::VmFd, pit: &kvm_pit_state2) -> Result<()> {
    let mut stopped = *pit;
    stopped.channels[0].mode = 0xff;
    stopped.flags &= !kvm_bindings::KVM_PIT_FLAGS_HPET_LEGACY;
    fd.set_pit2(&stopped)?;
    stopped = *pit;
    stopped.flags |= kvm_bindings::KVM_PIT_FLAGS_HPET_LEGACY;
    fd.set_pit2(&stopped)?;
    Ok(())
}

fn install_pit(fd: &kvm_ioctls::VmFd, pit: &kvm_pit_state2) -> Result<()> {
    if pit.flags & kvm_bindings::KVM_PIT_FLAGS_HPET_LEGACY != 0 {
        stop_pit(fd, pit)
    } else {
        fd.set_pit2(pit).map_err(Into::into)
    }
}

struct InterruptRecord {
    vcpus: Vec<VcpuRecord>,
    pic_master: kvm_irqchip,
    pic_slave: kvm_irqchip,
    ioapic: kvm_irqchip,
    pit: kvm_pit_state2,
    clock: kvm_clock_data,
}

fn capture_interrupts(vm: &Vm<state::Paused>, pit: kvm_pit_state2) -> Result<InterruptRecord> {
    vm.vcpus.records()?;
    let mut vcpus = vm.vcpus.records()?;
    vm.timers.overlay(&mut vcpus)?;
    for record in &vcpus {
        LapicTimer::from_record(record)?;
    }
    Ok(InterruptRecord {
        vcpus,
        pic_master: irqchip(&vm.vm_fd, KVM_IRQCHIP_PIC_MASTER)?,
        pic_slave: irqchip(&vm.vm_fd, KVM_IRQCHIP_PIC_SLAVE)?,
        ioapic: irqchip(&vm.vm_fd, KVM_IRQCHIP_IOAPIC)?,
        pit,
        clock: vm.vm_fd.get_clock()?,
    })
}

fn quiescent_interrupts(vm: &mut Vm<state::Paused>) -> Result<InterruptRecord> {
    vm.vcpus.records()?;
    match &vm.timers {
        Timers::Deferred { pit, .. } => capture_interrupts(vm, *pit),
        Timers::InPlace => {
            let pit = vm.vm_fd.get_pit2()?;
            validate_pit(&pit)?;
            vm.timers = Timers::Deferred {
                pit,
                lapics: BTreeMap::new(),
            };
            let captured = stop_pit(&vm.vm_fd, &pit).and_then(|()| capture_interrupts(vm, pit));
            match install_pit(&vm.vm_fd, &pit) {
                Ok(()) => {
                    vm.timers = Timers::InPlace;
                    captured
                }
                Err(restart) => Err(restart.context(match captured {
                    Ok(_) => "restore source PIT after capture".to_owned(),
                    Err(capture) => {
                        format!("restore source PIT after capture failure: {capture:#}")
                    }
                })),
            }
        }
    }
}

pub fn save(
    vm: &mut Vm<state::Paused>,
    config: &SnapshotConfig,
    ctx: &ProcessContext,
) -> Result<()> {
    ensure!(
        fs::symlink_metadata(&config.path).is_err(),
        "snapshot destination already exists"
    );
    let (parent, temp) = temp_dir(&config.path)?;
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&temp)
        .context("create snapshot staging directory")?;
    let result = (|| -> Result<()> {
        let devices = vm.devices.record()?;
        let interrupts = quiescent_interrupts(vm)?;
        let (host, _) = host(ctx)?;
        let (map, ledger, layout) = vm.memory.record();
        let view = vm.memory.view();
        let guest = view.memory();
        let mut ram_file = new_file(&temp.join(RAM))?;
        let mut ram = Vec::new();
        let mut offset = 0u64;
        let mut buffer = vec![0; CHUNK];
        for region in layout.regions().cloned() {
            let len = region.range.len().get();
            ram.push(RamExtent {
                region,
                file_offset: offset,
            });
            let mut copied = 0;
            while copied < len {
                let n = (len - copied).min(CHUNK as u64) as usize;
                guest.read_slice(
                    &mut buffer[..n],
                    GuestAddress(region.range.start().0 + copied),
                )?;
                ram_file.write_all(&buffer[..n])?;
                copied += n as u64;
            }
            offset += len;
        }
        ram_file.sync_all()?;
        let mut disks = Vec::new();
        for (index, disk) in vm.spec.disks.iter().enumerate() {
            let input = vm.devices.snapshot_file(&disk.id)?;
            if disk.read_only {
                disks.push(external_disk(
                    &input
                        .metadata()
                        .with_context(|| format!("disk {} metadata", disk.id))?,
                ));
            } else {
                let name = PathBuf::from(format!("disk-{index}.raw"));
                let len = capture_disk(input, &temp.join(&name))
                    .with_context(|| format!("capture disk {}", disk.id))?;
                disks.push(DiskContent::Captured { file: name, len });
            }
        }
        let manifest = Manifest {
            version: FORMAT_VERSION,
            spec: vm.spec.clone(),
            phys_bits: host.phys_bits,
            windows: map.windows().to_vec(),
            grants: ledger.grants().cloned().collect(),
            ram,
            devices,
            disks,
            vcpus: interrupts.vcpus,
            pic_master: interrupts.pic_master,
            pic_slave: interrupts.pic_slave,
            ioapic: interrupts.ioapic,
            pit: interrupts.pit,
            clock: interrupts.clock,
            host,
        };
        validate_manifest(&manifest, offset)?;
        let mut file = new_file(&temp.join(MANIFEST))?;
        serde_json::to_writer(&mut file, &manifest)?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        sync_dir(&temp)?;
        publish_no_replace(&temp, &config.path)?;
        sync_dir(&parent)
    })();
    if result.is_err() {
        let _ = fs::remove_dir_all(&temp);
    }
    result
}

pub fn restore(config: &SnapshotConfig, ctx: &ProcessContext) -> Result<Vm<state::Paused>> {
    let ram_path = config.path.join(RAM);
    let manifest: Manifest = serde_json::from_reader(File::open(config.path.join(MANIFEST))?)
        .context("decode snapshot manifest")?;
    validate_manifest(&manifest, fs::metadata(&ram_path)?.len())?;
    let (current, caps) = host(ctx)?;
    validate_host(&manifest, &current)?;
    validate_pit(&manifest.pit)?;
    for record in &manifest.vcpus {
        record.validate(&caps)?;
        LapicTimer::from_record(record)?;
    }
    let mut spec = manifest.spec.clone();
    let restored_disks = RestoredDisks::new()?;
    for (index, (disk, content)) in spec.disks.iter_mut().zip(&manifest.disks).enumerate() {
        match content {
            DiskContent::Captured { file, len } => {
                ensure!(
                    file == &PathBuf::from(format!("disk-{index}.raw")),
                    "invalid captured disk name"
                );
                let source = config.path.join(file);
                ensure!(
                    fs::symlink_metadata(&source)?.file_type().is_file(),
                    "captured disk must be a regular file"
                );
                ensure!(
                    fs::metadata(&source)?.len() == *len,
                    "captured disk length mismatch"
                );
                disk.path = restored_disks.directory.join(file);
                let mut output = new_file(&disk.path)?;
                let copied = std::io::copy(&mut File::open(&source)?, &mut output)?;
                ensure!(copied == *len, "captured disk changed during restore");
                output.sync_all()?;
            }
            DiskContent::External { .. } => {
                validate_external_disk(&disk.path, content)
                    .with_context(|| format!("read-only disk {}", disk.id))?;
            }
        }
    }
    let map = AddressMap::replay(
        PhysBits::new(manifest.phys_bits).context("invalid phys bits")?,
        manifest.windows.clone(),
    )
    .map_err(|e| anyhow!("replay address map: {e:?}"))?;
    let ledger = GpaLedger::replay(&map, manifest.grants.clone())
        .map_err(|e| anyhow!("replay GPA ledger: {e:?}"))?;
    let changes: Vec<_> = manifest
        .ram
        .iter()
        .map(|extent| crate::memory::LayoutChange::Add(extent.region))
        .collect();
    let layout =
        MemoryLayout::replay(&map, &changes).map_err(|e| anyhow!("replay memory layout: {e:?}"))?;
    let vm_fd = create_vm(ctx)?;
    let memory = GuestMemory::realize(
        &vm_fd,
        map.clone(),
        ledger,
        &layout,
        &Backing::AnonymousPrivate,
    )?;
    let resources = (|| -> Result<_> {
        let guest = memory.view();
        let guest = guest.memory();
        let mut input = File::open(&ram_path)?;
        let mut buffer = vec![0; CHUNK];
        for extent in &manifest.ram {
            let mut copied = 0;
            let len = extent.region.range.len().get();
            while copied < len {
                let n = (len - copied).min(CHUNK as u64) as usize;
                input.read_exact(&mut buffer[..n])?;
                guest.write_slice(
                    &buffer[..n],
                    GuestAddress(extent.region.range.start().0 + copied),
                )?;
                copied += n as u64;
            }
        }
        stop_pit(&vm_fd, &manifest.pit)?;
        let mut fds = Vec::new();
        let mut lapics = BTreeMap::new();
        for record in &manifest.vcpus {
            let fd = vm_fd.create_vcpu(record.id.0 as u64)?;
            lapics.insert(record.id, record.restore(&fd, &caps)?);
            fds.push((record.id, fd));
        }
        vm_fd.set_clock(&kvm_clock_data {
            clock: manifest.clock.clock,
            flags: 0,
            ..Default::default()
        })?;
        vm_fd.set_irqchip(&manifest.pic_master)?;
        vm_fd.set_irqchip(&manifest.pic_slave)?;
        vm_fd.set_irqchip(&manifest.ioapic)?;
        let mut devices = Devices::restore(&manifest.devices, &spec, &vm_fd, memory.view(), &map)?;
        devices.pause()?;
        match spawn_vcpus(fds, &devices, &caps) {
            Ok(vcpus) => Ok((
                vcpus,
                devices,
                Timers::Deferred {
                    pit: manifest.pit,
                    lapics,
                },
            )),
            Err(error) => {
                drop(devices);
                Err(error)
            }
        }
    })();
    match resources {
        Ok((vcpus, devices, timers)) => Ok(Vm::from_restored(
            vcpus,
            devices,
            vm_fd,
            memory,
            spec,
            restored_disks,
            timers,
        )),
        Err(error) => {
            drop(vm_fd);
            drop(memory);
            Err(error)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;
    use crate::vcpu::tests::TimerGuest;

    fn pit_record(count: u32) -> kvm_pit_state2 {
        let mut pit = kvm_pit_state2::default();
        for channel in &mut pit.channels {
            channel.mode = 0xff;
        }
        pit.channels[0].mode = 3;
        pit.channels[0].count = count;
        pit.channels[0].gate = 1;
        pit
    }

    fn route_pit(guest: &TimerGuest) -> Result<()> {
        let mut ioapic = irqchip(&guest.vm, KVM_IRQCHIP_IOAPIC)?;
        unsafe {
            ioapic.chip.ioapic.redirtbl[0].bits = 0x41 | (1 << 15);
        }
        guest.vm.set_irqchip(&ioapic)?;
        Ok(())
    }

    fn remote_irr(guest: &TimerGuest) -> Result<bool> {
        let chip = irqchip(&guest.vm, KVM_IRQCHIP_IOAPIC)?;
        Ok(unsafe { chip.chip.ioapic.redirtbl[0].bits & (1 << 14) != 0 })
    }

    fn pit_visible(guest: &TimerGuest) -> Result<bool> {
        let lapic = guest.fd.get_lapic()?;
        Ok([0x120, 0x220].into_iter().any(|offset| {
            u32::from_le_bytes(std::array::from_fn(|i| lapic.regs[offset + i] as u8)) & 2 != 0
        }))
    }

    #[test]
    fn pit_classification_rejects_opaque_one_shot_completion() {
        for mode in 0..=0xff {
            let mut pit = pit_record(100);
            pit.channels[0].mode = mode;
            assert_eq!(validate_pit(&pit).is_ok(), matches!(mode, 2 | 3 | 0xff));
            pit.flags = kvm_bindings::KVM_PIT_FLAGS_HPET_LEGACY;
            assert!(validate_pit(&pit).is_ok());
        }
    }

    #[test]
    fn kvm_pit_quiescence_closes_the_lapic_ioapic_capture_race() -> Result<()> {
        let guest = TimerGuest::new()?;
        route_pit(&guest)?;
        let pit = pit_record(60_000);
        guest.vm.set_pit2(&pit)?;
        stop_pit(&guest.vm, &pit)?;
        let visible = pit_visible(&guest)?;
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(remote_irr(&guest)?, visible);
        assert_eq!(pit_visible(&guest)?, visible);
        for _ in 0..3 {
            stop_pit(&guest.vm, &pit)?;
            std::thread::sleep(Duration::from_millis(60));
            assert_eq!(
                remote_irr(&guest)?,
                visible,
                "repeated HPET-legacy stop must not restart PIT"
            );
        }
        install_pit(&guest.vm, &pit)?;
        let until = Instant::now() + Duration::from_secs(2);
        while !remote_irr(&guest)? && Instant::now() < until {
            std::thread::yield_now();
        }
        assert!(remote_irr(&guest)?);
        stop_pit(&guest.vm, &pit)?;
        assert!(pit_visible(&guest)?);
        std::thread::sleep(Duration::from_millis(60));
        assert_eq!(remote_irr(&guest)?, pit_visible(&guest)?);
        Ok(())
    }

    #[test]
    fn kvm_pit_restore_preserves_visible_pending_and_periodic_eoi_progress() -> Result<()> {
        let source = TimerGuest::new()?;
        route_pit(&source)?;
        let pit = pit_record(20_000);
        source.vm.set_pit2(&pit)?;
        let until = Instant::now() + Duration::from_secs(2);
        while !remote_irr(&source)? && Instant::now() < until {
            std::thread::yield_now();
        }
        stop_pit(&source.vm, &pit)?;
        assert!(remote_irr(&source)? && pit_visible(&source)?);
        let record = source.record()?;
        let chips = [
            KVM_IRQCHIP_PIC_MASTER,
            KVM_IRQCHIP_PIC_SLAVE,
            KVM_IRQCHIP_IOAPIC,
        ]
        .map(|id| irqchip(&source.vm, id))
        .into_iter()
        .collect::<Result<Vec<_>>>()?;
        let mut restored = TimerGuest::new()?;
        source.copy_ram(&restored)?;
        stop_pit(&restored.vm, &pit)?;
        let timer = record.restore(&restored.fd, &restored.caps)?;
        for chip in &chips {
            restored.vm.set_irqchip(chip)?;
        }
        std::thread::sleep(Duration::from_millis(80));
        assert!(remote_irr(&restored)? && pit_visible(&restored)?);
        assert_eq!(restored.count(0x41)?, 0);
        restored.run_until(0x41, 1)?;
        let until = Instant::now() + Duration::from_secs(2);
        loop {
            if restored.step()? == 0x80 {
                break;
            }
            ensure!(Instant::now() < until, "restored EOI timed out");
        }
        assert!(
            !remote_irr(&restored)?,
            "restored EOI must acknowledge PIT remote IRR"
        );
        let (reports, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let TimerGuest {
            vm,
            fd,
            caps,
            memory,
        } = restored;
        let count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let worker_count = count.clone();
        let handle = crate::vcpu::VcpuHandle::spawn(VcpuId(0), fd, caps, reports, move |exit| {
            if matches!(exit, crate::vcpu::IoExit::PioWrite(0x81, _)) {
                worker_count.fetch_add(1, Ordering::SeqCst);
            }
            Ok(None)
        })?;
        handle.arm_timer(timer)?;
        install_pit(&vm, &pit)?;
        handle.run();
        let until = Instant::now() + Duration::from_secs(2);
        while count.load(Ordering::SeqCst) < 2 && Instant::now() < until {
            std::thread::yield_now();
        }
        handle.park();
        let saved = handle.record()?;
        assert!(
            count.load(Ordering::SeqCst) >= 2,
            "periodic PIT must continue after restored EOI"
        );
        assert_eq!(saved.id, VcpuId(0));
        assert!(rx.try_recv().is_ok());
        drop(handle);
        drop(vm);
        drop(memory);
        Ok(())
    }

    #[test]
    fn dense_vcpu_ids_are_valid() {
        for count in [1, 2, crate::acpi::MAX_VCPUS] {
            assert!(validate_vcpu_ids((0..count).map(VcpuId), count as usize).is_ok());
        }
    }

    #[test]
    fn sparse_vcpu_ids_are_valid() {
        assert!(validate_vcpu_ids([0, 3].into_iter().map(VcpuId), 2).is_ok());
    }

    #[test]
    fn highest_legal_vcpu_id_is_valid_without_renumbering() {
        assert!(
            validate_vcpu_ids([0, crate::acpi::MAX_VCPUS - 1].into_iter().map(VcpuId), 2).is_ok()
        );
    }

    #[test]
    fn vcpu_record_count_must_match_metadata() {
        for count in [1, 3] {
            assert!(validate_vcpu_ids([0, 3].into_iter().map(VcpuId), count).is_err());
        }
    }

    #[test]
    fn empty_vcpu_ids_are_rejected() {
        assert!(validate_vcpu_ids([].into_iter(), 0).is_err());
        assert!(validate_vcpu_ids([].into_iter(), 1).is_err());
    }

    #[test]
    fn missing_bsp_is_rejected() {
        assert!(validate_vcpu_ids([1, 3].into_iter().map(VcpuId), 2).is_err());
    }

    #[test]
    fn unsorted_vcpu_ids_are_rejected() {
        assert!(validate_vcpu_ids([0, 3, 1].into_iter().map(VcpuId), 3).is_err());
        assert!(validate_vcpu_ids([3, 0].into_iter().map(VcpuId), 2).is_err());
    }

    #[test]
    fn duplicate_vcpu_ids_are_rejected() {
        assert!(validate_vcpu_ids([0, 0].into_iter().map(VcpuId), 2).is_err());
        assert!(validate_vcpu_ids([0, 3, 3].into_iter().map(VcpuId), 3).is_err());
    }

    #[test]
    fn out_of_range_vcpu_ids_are_rejected() {
        for id in [crate::acpi::MAX_VCPUS, crate::acpi::MAX_VCPUS + 1, u32::MAX] {
            assert!(validate_vcpu_ids([0, id].into_iter().map(VcpuId), 2).is_err());
        }
    }

    #[test]
    fn publication_never_replaces_an_existing_directory() -> Result<()> {
        let owner = RestoredDisks::new()?;
        let source = owner.directory.join("staging");
        let destination = owner.directory.join("snapshot");
        fs::create_dir(&source)?;
        fs::create_dir(&destination)?;
        assert!(publish_no_replace(&source, &destination).is_err());
        assert!(source.is_dir());
        assert!(destination.is_dir());
        fs::remove_dir(&destination)?;
        new_file(&source.join("manifest"))?.write_all(b"complete")?;
        publish_no_replace(&source, &destination)?;
        assert!(!source.exists());
        assert_eq!(fs::read(destination.join("manifest"))?, b"complete");
        Ok(())
    }

    fn replace_disk(path: &Path, contents: &[u8]) -> Result<()> {
        let replacement = path.with_extension("replacement");
        let modified = fs::metadata(path)?.modified()?;
        let mut file = new_file(&replacement)?;
        file.write_all(contents)?;
        file.set_times(fs::FileTimes::new().set_modified(modified))?;
        fs::rename(replacement, path)?;
        Ok(())
    }

    #[test]
    fn disk_capture_keeps_opened_inode_after_atomic_path_replacement() -> Result<()> {
        let owner = RestoredDisks::new()?;
        let path = owner.directory.join("disk.raw");
        new_file(&path)?.write_all(b"old-disk")?;
        let opened = File::open(&path)?;
        let original = external_disk(&opened.metadata()?);
        replace_disk(&path, b"new-disk")?;
        assert_eq!(external_disk(&opened.metadata()?), original);
        assert_eq!(fs::read(&path)?, b"new-disk");
        for index in 0..2 {
            let destination = owner.directory.join(format!("captured-{index}.raw"));
            assert_eq!(capture_disk(opened.try_clone()?, &destination)?, 8);
            assert_eq!(fs::read(destination)?, b"old-disk");
        }
        Ok(())
    }

    #[test]
    fn read_only_disk_replacement_is_rejected_even_with_matching_size_and_mtime() -> Result<()> {
        let owner = RestoredDisks::new()?;
        let path = owner.directory.join("disk.raw");
        new_file(&path)?.write_all(b"old-disk")?;
        let opened = File::open(&path)?;
        let before = opened.metadata()?;
        let content = external_disk(&before);
        validate_external_disk(&path, &content)?;
        replace_disk(&path, b"new-disk")?;
        let after = fs::metadata(&path)?;
        assert_eq!(before.len(), after.len());
        assert_eq!(
            (before.mtime(), before.mtime_nsec()),
            (after.mtime(), after.mtime_nsec())
        );
        assert_ne!(before.ino(), after.ino());
        // Save observes the old inode even if replacement happened before save.
        assert_eq!(external_disk(&opened.metadata()?), content);
        assert!(validate_external_disk(&path, &content).is_err());
        let encoded = serde_json::to_vec(&content)?;
        assert_eq!(serde_json::from_slice::<DiskContent>(&encoded)?, content);
        assert!(
            serde_json::from_value::<DiskContent>(serde_json::json!({
                "External": { "len": 8, "modified_ns": 0 }
            }))
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn irqchip_identity_validation_rejects_swapped_and_invalid_fields_without_kvm() {
        let chips = [
            KVM_IRQCHIP_PIC_MASTER,
            KVM_IRQCHIP_PIC_SLAVE,
            KVM_IRQCHIP_IOAPIC,
        ]
        .map(|chip_id| kvm_irqchip {
            chip_id,
            ..Default::default()
        });
        assert!(validate_irqchips(&chips[0], &chips[1], &chips[2]).is_ok());
        for (first, second) in [(0, 1), (0, 2), (1, 2)] {
            let mut swapped = chips;
            swapped.swap(first, second);
            assert!(validate_irqchips(&swapped[0], &swapped[1], &swapped[2]).is_err());
        }
        for index in 0..3 {
            let mut bad = chips;
            bad[index].chip_id = u32::MAX;
            assert!(validate_irqchips(&bad[0], &bad[1], &bad[2]).is_err());
        }
        assert!(validate_irqchips(&chips[0], &chips[0], &chips[0]).is_err());
    }

    #[test]
    fn cpuid_xsave_size_is_not_a_feature_bitmap() {
        let guest = kvm_cpuid_entry2 {
            function: 0xd,
            index: 1,
            eax: 1,
            ebx: 832,
            ecx: 1,
            edx: 1,
            ..Default::default()
        };
        let host = kvm_cpuid_entry2 {
            eax: 3,
            ebx: 2432,
            ecx: 3,
            edx: 3,
            ..guest
        };
        assert!(feature_subset(&[guest], &[host]).is_ok());
    }

    #[test]
    fn cpuid_os_enabled_bits_are_guest_runtime_state() {
        for (function, base, runtime) in [(1, 1 << 26, 1 << 27), (7, 1 << 3, 1 << 4)] {
            for guest_runtime in [0, runtime] {
                for host_runtime in [0, runtime] {
                    let guest = kvm_cpuid_entry2 {
                        function,
                        ecx: base | guest_runtime,
                        ..Default::default()
                    };
                    let host = kvm_cpuid_entry2 {
                        ecx: base | host_runtime,
                        ..guest
                    };
                    assert!(feature_subset(&[guest], &[host]).is_ok());
                }
            }
        }
        // Leaf 1 values captured from a running guest and GET_SUPPORTED_CPUID.
        let guest = kvm_cpuid_entry2 {
            function: 1,
            ecx: 0xfff8_3203,
            ..Default::default()
        };
        let host = kvm_cpuid_entry2 {
            ecx: 0xf7f8_3203,
            ..guest
        };
        assert!(feature_subset(&[guest], &[host]).is_ok());
    }

    #[test]
    fn cpuid_os_enabled_bits_require_recorded_base_features() {
        for (function, base, runtime, error) in [
            (1, 1 << 26, 1 << 27, "guest CPUID OSXSAVE requires XSAVE"),
            (7, 1 << 3, 1 << 4, "guest CPUID OSPKE requires PKU"),
        ] {
            let guest = kvm_cpuid_entry2 {
                function,
                ecx: runtime,
                ..Default::default()
            };
            for ecx in [0, base, runtime, base | runtime] {
                let host = kvm_cpuid_entry2 { ecx, ..guest };
                assert_eq!(
                    feature_subset(&[guest], &[host]).unwrap_err().to_string(),
                    error
                );
            }
        }
    }

    #[test]
    fn cpuid_os_enabled_bits_do_not_hide_missing_host_features() {
        for (function, base, runtime) in [(1, 1 << 26, 1 << 27), (7, 1 << 3, 1 << 4)] {
            for guest_runtime in [0, runtime] {
                let guest = kvm_cpuid_entry2 {
                    function,
                    ecx: base | guest_runtime,
                    ..Default::default()
                };
                for ecx in [0, runtime] {
                    let host = kvm_cpuid_entry2 { ecx, ..guest };
                    assert_eq!(
                        feature_subset(&[guest], &[host]).unwrap_err().to_string(),
                        format!("host lacks CPUID features in leaf {:x?}", (function, 0))
                    );
                }
                for unsupported in [1, 1 << 5] {
                    let guest = kvm_cpuid_entry2 {
                        ecx: guest.ecx | unsupported,
                        ..guest
                    };
                    let host = kvm_cpuid_entry2 {
                        ecx: base | runtime,
                        ..guest
                    };
                    assert!(feature_subset(&[guest], &[host]).is_err());
                }
            }
        }
    }

    #[test]
    fn kvm_cpuid_runtime_bits_follow_guest_cr4() -> Result<()> {
        let kvm = match kvm_ioctls::Kvm::new() {
            Ok(kvm) => kvm,
            Err(error) if [libc::ENOENT, libc::EACCES, libc::ENODEV].contains(&error.errno()) => {
                eprintln!("KVM CPUID runtime regression unavailable: {error}");
                return Ok(());
            }
            Err(error) => return Err(error.into()),
        };
        let supported = kvm.get_supported_cpuid(KVM_MAX_CPUID_ENTRIES)?;
        let vm = kvm.create_vm()?;
        let vcpu = vm.create_vcpu(0)?;
        vcpu.set_cpuid2(&supported)?;
        let mut sregs = vcpu.get_sregs()?;
        for (function, base, runtime, cr4, name) in [
            (1, 1 << 26, 1 << 27, 1 << 18, "XSAVE"),
            (7, 1 << 3, 1 << 4, 1 << 22, "PKU"),
        ] {
            if !supported
                .as_slice()
                .iter()
                .any(|e| (e.function, e.index) == (function, 0) && e.ecx & base != 0)
            {
                eprintln!("KVM CPUID runtime {name} branch skipped: host lacks {name}");
                continue;
            }
            for enabled in [false, true, false] {
                sregs.cr4 = (sregs.cr4 & !cr4) | if enabled { cr4 } else { 0 };
                vcpu.set_sregs(&sregs)?;
                let guest = vcpu.get_cpuid2(KVM_MAX_CPUID_ENTRIES)?;
                let entry = guest
                    .as_slice()
                    .iter()
                    .find(|e| (e.function, e.index) == (function, 0))
                    .context("guest CPUID feature leaf missing")?;
                assert_eq!(entry.ecx & runtime != 0, enabled, "{name} runtime bit");
                feature_subset(guest.as_slice(), supported.as_slice())?;
            }
        }
        Ok(())
    }

    #[test]
    fn cpuid_feature_bitmap_registers_reject_unsupported_bits() {
        for (function, index, registers) in [
            (1, 0, &[2, 3][..]),
            (7, 0, &[1, 2, 3][..]),
            (0xd, 1, &[0, 2, 3][..]),
            (0x8000_0001, 0, &[2, 3][..]),
        ] {
            for &register in registers {
                let guest = kvm_cpuid_entry2 {
                    function,
                    index,
                    eax: u32::from(register == 0),
                    ebx: u32::from(register == 1),
                    ecx: u32::from(register == 2),
                    edx: u32::from(register == 3),
                    ..Default::default()
                };
                let host = kvm_cpuid_entry2 {
                    function,
                    index,
                    ..Default::default()
                };
                assert!(feature_subset(&[guest], &[guest]).is_ok());
                assert!(feature_subset(&[guest], &[host]).is_err());
            }
        }
    }

    fn cpuid_host(cpuid: Vec<kvm_cpuid_entry2>) -> HostRecord {
        HostRecord {
            phys_bits: 48,
            max_vcpus: 254,
            xsave_bytes: 4096,
            msr_indices: vec![0x10],
            cpuid,
        }
    }

    fn cpuid_manifest(cpuid: Vec<kvm_cpuid_entry2>) -> Manifest {
        Manifest {
            version: FORMAT_VERSION,
            spec: crate::lifecycle::ConfigDraft {
                boot: Some(api::boot::BootConfig {
                    kernel: "/kernel".into(),
                    cmdline: None,
                    initrd: None,
                }),
                ..Default::default()
            }
            .validate()
            .unwrap(),
            phys_bits: 48,
            windows: vec![],
            grants: vec![],
            ram: vec![],
            devices: DevicesRecord {
                version: 1,
                platform: Default::default(),
                platform_state: Default::default(),
                pm: Default::default(),
                devices: vec![],
            },
            disks: vec![],
            vcpus: vec![],
            pic_master: Default::default(),
            pic_slave: Default::default(),
            ioapic: Default::default(),
            pit: Default::default(),
            clock: Default::default(),
            host: cpuid_host(cpuid),
        }
    }

    fn cpuid_entry(function: u32, index: u32) -> kvm_cpuid_entry2 {
        kvm_cpuid_entry2 {
            function,
            index,
            flags: 1,
            eax: 0x1234_5678,
            ebx: 0xabcd_ef01,
            ecx: 0x2345_6789,
            edx: 0x3456_789a,
            padding: [1, 2, 3],
        }
    }

    #[test]
    fn host_cpuid_accepts_cpu_identity_changes_without_mutating_records() {
        let recorded = vec![
            cpuid_entry(1, 0),
            cpuid_entry(0xb, 0),
            cpuid_entry(0xb, 1),
            cpuid_entry(0x1f, 0),
            cpuid_entry(0x1f, 1),
            cpuid_entry(0x8000_001e, 0),
        ];
        let mut current = recorded.clone();
        current[0].ebx ^= 0xff00_0000;
        for entry in &mut current[1..5] {
            entry.edx ^= u32::MAX;
        }
        current[5].eax ^= u32::MAX;
        current[5].ebx ^= 0xff;
        current[5].ecx ^= 0xff;
        assert_ne!(recorded, current);
        let manifest = cpuid_manifest(recorded.clone());
        let host = cpuid_host(current.clone());
        assert!(validate_host(&manifest, &host).is_ok());
        assert_eq!(manifest.host.cpuid, recorded);
        assert_eq!(host.cpuid, current);
    }

    #[test]
    fn host_cpuid_checks_every_bit_except_cpu_identity() {
        // Allowed differences by EAX/EBX/ECX/EDX. Include unrelated leaves
        // and nonzero indices to ensure the identity masks stay leaf-local.
        for (function, index, identity_masks) in [
            (0, 0, [0; 4]),
            (1, 0, [0, 0xff00_0000, 0, 0]),
            (1, 1, [0; 4]),
            (4, 0, [0; 4]),
            (7, 0, [0; 4]),
            (7, 1, [0; 4]),
            (0xb, 0, [0, 0, 0, u32::MAX]),
            (0xb, 1, [0, 0, 0, u32::MAX]),
            (0x1f, 0, [0, 0, 0, u32::MAX]),
            (0x1f, 1, [0, 0, 0, u32::MAX]),
            (0xd, 0, [0; 4]),
            (0xd, 1, [0; 4]),
            (0xd, 2, [0; 4]),
            (0x8000_0000, 0, [0; 4]),
            (0x8000_0001, 0, [0; 4]),
            (0x8000_001d, 0, [0; 4]),
            (0x8000_001e, 0, [u32::MAX, 0xff, 0xff, 0]),
            (0x8000_001e, 1, [0; 4]),
        ] {
            let recorded = cpuid_entry(function, index);
            let manifest = cpuid_manifest(vec![recorded]);
            for (register, identity_mask) in identity_masks.into_iter().enumerate() {
                for bit in 0..32 {
                    let mask = 1 << bit;
                    let mut current = recorded;
                    match register {
                        0 => current.eax ^= mask,
                        1 => current.ebx ^= mask,
                        2 => current.ecx ^= mask,
                        3 => current.edx ^= mask,
                        _ => unreachable!(),
                    }
                    let result = validate_host(&manifest, &cpuid_host(vec![current]));
                    assert_eq!(
                        result.is_ok(),
                        identity_mask & mask != 0,
                        "leaf {function:#x}, index {index}, register {register}, bit {bit}"
                    );
                    if let Err(error) = result {
                        assert_eq!(error.to_string(), "host CPUID model/layout mismatch");
                    }
                }
            }
        }
    }

    #[test]
    fn cpuid_numeric_fields_and_hypervisor_bit_are_not_host_features() {
        for function in [1, 7, 0x8000_0001] {
            let guest = kvm_cpuid_entry2 {
                function,
                eax: 1,
                ebx: u32::from(function != 7),
                ecx: if function == 1 { 1 << 31 } else { 0 },
                ..Default::default()
            };
            let host = kvm_cpuid_entry2 {
                function,
                ..Default::default()
            };
            assert!(feature_subset(&[guest], &[host]).is_ok());
        }
        let vendor = kvm_cpuid_entry2 {
            ebx: u32::from_le_bytes(*b"Genu"),
            edx: u32::from_le_bytes(*b"ineI"),
            ecx: u32::from_le_bytes(*b"ntel"),
            ..Default::default()
        };
        assert!(feature_subset(&[vendor], &[vendor]).is_ok());
        let other = kvm_cpuid_entry2 { ebx: 0, ..vendor };
        assert!(feature_subset(&[vendor], &[other]).is_err());
    }

    #[test]
    fn host_cpuid_canonicalization_is_idempotent() {
        for function in [0, 1, 4, 7, 0xb, 0x1f, 0xd, 0x8000_001e] {
            for index in [0, 1] {
                let canonical = canonical_host_cpuid_entry(cpuid_entry(function, index));
                assert_eq!(canonical_host_cpuid_entry(canonical), canonical);
            }
        }
    }

    #[test]
    fn host_cpuid_preserves_entry_count_and_order_contract() {
        let recorded = vec![cpuid_entry(1, 0), cpuid_entry(0, 0)];
        let manifest = cpuid_manifest(recorded.clone());
        assert!(validate_host(&manifest, &cpuid_host(recorded.clone())).is_ok());
        let mut reordered = recorded.clone();
        reordered.swap(0, 1);
        let mut extra = recorded.clone();
        extra.push(recorded[0]);
        for current in [vec![], recorded[..1].to_vec(), reordered, extra] {
            assert_eq!(
                validate_host(&manifest, &cpuid_host(current))
                    .unwrap_err()
                    .to_string(),
                "host CPUID model/layout mismatch"
            );
        }
    }

    #[test]
    fn host_cpuid_rejects_entry_metadata_changes() {
        for function in [1, 0xb, 0x1f, 0x8000_001e] {
            let recorded = cpuid_entry(function, 0);
            let manifest = cpuid_manifest(vec![recorded]);
            for field in 0..6 {
                let mut current = recorded;
                match field {
                    0 => current.function ^= 1,
                    1 => current.index ^= 1,
                    2 => current.flags ^= 1,
                    3..=5 => current.padding[field - 3] ^= 1,
                    _ => unreachable!(),
                }
                assert_eq!(
                    validate_host(&manifest, &cpuid_host(vec![current]))
                        .unwrap_err()
                        .to_string(),
                    "host CPUID model/layout mismatch"
                );
            }
        }
    }

    #[test]
    fn host_cpuid_comparison_never_canonicalizes_guest_cpuid() {
        let recorded = vec![cpuid_entry(1, 0), cpuid_entry(0xb, 0)];
        let mut manifest = cpuid_manifest(recorded.clone());
        let mut guest_cpuid = recorded.clone();
        guest_cpuid[0].ebx = 0x0720_0800;
        guest_cpuid[1].edx = 7;
        manifest.vcpus.push(VcpuRecord {
            id: VcpuId(7),
            cpuid: guest_cpuid.clone(),
            regs: Default::default(),
            sregs: Default::default(),
            fpu: kvm_bindings::kvm_fpu::default().into(),
            xsave: vec![],
            xcrs: None,
            msrs: vec![],
            lapic: Default::default(),
            mp: Default::default(),
            events: Default::default(),
            debug: Default::default(),
            tsc_khz: 0,
        });
        let mut current = recorded;
        current[0].ebx ^= 0xff00_0000;
        current[1].edx ^= u32::MAX;
        assert!(validate_host(&manifest, &cpuid_host(current)).is_ok());
        assert_eq!(manifest.vcpus[0].cpuid, guest_cpuid);
    }

    #[test]
    fn cpuid_feature_subset_is_checked() {
        let leaf = |ecx| kvm_cpuid_entry2 {
            function: 1,
            ecx,
            ..Default::default()
        };
        assert!(feature_subset(&[leaf(1)], &[leaf(3)]).is_ok());
        assert!(feature_subset(&[leaf(4)], &[leaf(3)]).is_err());
    }
}

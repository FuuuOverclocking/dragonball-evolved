//! Local snapshot format and side-effect shell.
//!
//! The manifest records allocations and device/vCPU state. Restore replays
//! these records; it never re-plans memory or reloads the kernel.

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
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
use crate::lifecycle::{VcpuId, Vm, VmSpec, create_vm, spawn_vcpus, state};
use crate::memory::{
    AddressMap, Backing, GpaLedger, Grant, GuestMemory, MemoryLayout, PhysBits, RamRegion, Window,
};
use crate::vcpu::{StateCapabilities, VcpuRecord};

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
    External { len: u64, modified_ns: i128 },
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
                let ecx_mask = if leaf.0 == 1 { !(1 << 31) } else { u32::MAX };
                ensure!(
                    r.ecx & ecx_mask & !h.ecx == 0 && r.edx & !h.edx == 0,
                    "host lacks CPUID features in leaf {leaf:x?}"
                );
                ensure!(
                    leaf.0 == 1 || r.ebx & !h.ebx == 0,
                    "host lacks CPUID features in leaf {leaf:x?}"
                );
            }
        }
    }
    Ok(())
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
    // equality checks XSAVE component offsets, model, cache topology and all
    // feature leaves, not merely a hand-picked subset of feature bits.
    ensure!(
        host.cpuid == m.host.cpuid,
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

pub fn save(vm: &Vm<state::Paused>, config: &SnapshotConfig, ctx: &ProcessContext) -> Result<()> {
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
        // Freeze happened before Paused. These reads mutate no guest state.
        let (map, ledger, layout) = vm.memory.record();
        let view = vm.memory.view();
        let guest = view.memory();
        let mut ram_file = new_file(&temp.join(RAM))?;
        let mut ram = Vec::new();
        let mut offset = 0u64;
        let mut buffer = vec![0; CHUNK];
        for region in layout.regions().into_iter().cloned() {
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
            let meta =
                fs::metadata(&disk.path).with_context(|| format!("disk {} metadata", disk.id))?;
            if disk.read_only {
                disks.push(DiskContent::External {
                    len: meta.len(),
                    modified_ns: meta.mtime() as i128 * 1_000_000_000 + meta.mtime_nsec() as i128,
                });
            } else {
                let name = PathBuf::from(format!("disk-{index}.raw"));
                // Device pause drains requests. Flush the backing inode too,
                // even if the guest never issued a virtio FLUSH request.
                OpenOptions::new()
                    .write(true)
                    .open(&disk.path)?
                    .sync_all()?;
                let mut input = File::open(&disk.path)?;
                let mut output = new_file(&temp.join(&name))?;
                std::io::copy(&mut input, &mut output)?;
                output.sync_all()?;
                let after = fs::metadata(&disk.path)?;
                ensure!(
                    output.metadata()?.len() == meta.len()
                        && after.len() == meta.len()
                        && (after.mtime(), after.mtime_nsec()) == (meta.mtime(), meta.mtime_nsec()),
                    "disk {} changed while captured",
                    disk.id
                );
                disks.push(DiskContent::Captured {
                    file: name,
                    len: meta.len(),
                });
            }
        }
        let (host, _) = host(ctx)?;
        let manifest = Manifest {
            version: FORMAT_VERSION,
            spec: vm.spec.clone(),
            phys_bits: host.phys_bits,
            windows: map.windows().to_vec(),
            grants: ledger.grants().cloned().collect(),
            ram,
            devices: vm.devices.record()?,
            disks,
            vcpus: vm.vcpus.records()?,
            pic_master: irqchip(&vm.vm_fd, KVM_IRQCHIP_PIC_MASTER)?,
            pic_slave: irqchip(&vm.vm_fd, KVM_IRQCHIP_PIC_SLAVE)?,
            ioapic: irqchip(&vm.vm_fd, KVM_IRQCHIP_IOAPIC)?,
            pit: vm.vm_fd.get_pit2()?,
            clock: vm.vm_fd.get_clock()?,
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
    for record in &manifest.vcpus {
        record.validate(&caps)?;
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
            DiskContent::External { len, modified_ns } => {
                let meta = fs::metadata(&disk.path)?;
                let now = meta.mtime() as i128 * 1_000_000_000 + meta.mtime_nsec() as i128;
                ensure!(
                    meta.len() == *len && now == *modified_ns,
                    "read-only disk {} changed",
                    disk.id
                );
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
        vm_fd.set_irqchip(&manifest.pic_master)?;
        vm_fd.set_irqchip(&manifest.pic_slave)?;
        vm_fd.set_irqchip(&manifest.ioapic)?;
        vm_fd.set_pit2(&manifest.pit)?;
        let mut devices = Devices::restore(&manifest.devices, &spec, &vm_fd, memory.view(), &map)?;
        // Restore must remain quiescent even if a backend's construction starts
        // a worker. No vCPU is spawned before the device barrier is confirmed.
        devices.pause()?;
        let vcpus = (|| -> Result<_> {
            let mut fds = Vec::new();
            for record in &manifest.vcpus {
                let fd = vm_fd.create_vcpu(record.id.0 as u64)?;
                record.restore(&fd, &caps)?;
                fds.push((record.id, fd));
            }
            let vcpus = spawn_vcpus(fds, &devices, &caps)?;
            let clock = kvm_clock_data {
                clock: manifest.clock.clock,
                flags: 0,
                ..Default::default()
            };
            vm_fd.set_clock(&clock)?;
            Ok(vcpus)
        })();
        match vcpus {
            Ok(vcpus) => Ok((vcpus, devices)),
            Err(error) => {
                drop(devices);
                Err(error)
            }
        }
    })();
    match resources {
        Ok((vcpus, devices)) => Ok(Vm::from_restored(
            vcpus,
            devices,
            vm_fd,
            memory,
            spec,
            restored_disks,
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
    use super::*;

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

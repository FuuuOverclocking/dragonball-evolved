use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io;
use std::os::fd::AsFd;
use std::path::PathBuf;

use api::snapshot::RestoreVm;
use api::{ApiError, ApiErrorKind};
use logger::info_unlimited;
use memory::{HostMemory, MemoryMap, RestoreValidationError, RestoreValidationInput, ShellError};
use serde::Deserialize;

use crate::arch::x86_64::acpi::MAX_XAPIC_VCPUS;
use crate::arch::x86_64::memory::{GUEST_RAM_BACKING, boot_slot_candidates};
use crate::machine::{self, SpecError};
use crate::snapshot::memory_file::{self, CopyError};
use crate::snapshot::{DiskStamp, MEMORY_FILE, MachineState, STATE_FILE, VERSION};
use crate::task::{CancelFlag, Cancelled};

/// A snapshot that was read, except for its disks.
pub(crate) struct Loaded {
    pub machine: MachineState,
    /// The memory that `machine` describes, with its content.
    pub host_mem: HostMemory,
    /// What each disk has to look like. A disk that takes the place of the saved one only needs its
    /// size.
    pub disks: Vec<DiskStamp>,
}

/// The one thing in the state file that every version has.
#[derive(Deserialize)]
struct Header {
    version: u32,
}

/// What the state file holds, see `save`.
#[derive(Deserialize)]
struct Document {
    disks: BTreeMap<String, DiskStamp>,
    machine: MachineState,
}

/// Why a directory cannot be restored from.
#[derive(Debug, thiserror::Error)]
pub(crate) enum LoadError {
    #[error("{0:?} has no complete snapshot")]
    Missing(PathBuf),
    #[error("{action}: {source}")]
    Io {
        action: &'static str,
        source: io::Error,
    },
    #[error("the snapshot has version {0}, and this VMM only reads version {VERSION}")]
    Version(u32),
    #[error("decode the state: {0}")]
    Decode(#[from] serde_json::Error),
    #[error("the snapshot has {0} vCPUs, which is not supported")]
    Vcpus(usize),
    #[error(transparent)]
    Devices(#[from] SpecError),
    #[error("the snapshot does not say what disk {0:?} looks like")]
    NoStamp(String),
    #[error("the memory of the snapshot is not that of a VM like this")]
    MemoryMap,
    #[error(transparent)]
    MemoryLayout(#[from] RestoreValidationError),
    #[error("the memory file has {actual} bytes instead of {expected}")]
    MemorySize { actual: u64, expected: u64 },
    #[error("create the memory: {0}")]
    HostMemory(#[from] ShellError),
    #[error(transparent)]
    Cancelled(#[from] Cancelled),
    #[error("reading the snapshot panicked")]
    Panicked,
}

impl LoadError {
    /// Says what was tried, for an error of the host.
    pub(crate) fn io(action: &'static str) -> impl FnOnce(io::Error) -> Self {
        move |source| Self::Io { action, source }
    }
}

impl From<LoadError> for ApiError {
    fn from(error: LoadError) -> Self {
        let kind = match error {
            LoadError::Missing(_)
            | LoadError::Decode(_)
            | LoadError::Devices(_)
            | LoadError::NoStamp(_)
            | LoadError::MemoryMap
            | LoadError::MemoryLayout(_)
            | LoadError::MemorySize { .. } => ApiErrorKind::InvalidArgument,
            LoadError::Version(_) | LoadError::Vcpus(_) => ApiErrorKind::Unsupported,
            LoadError::Cancelled(_) => ApiErrorKind::ShuttingDown,
            LoadError::Io { .. } | LoadError::HostMemory(_) | LoadError::Panicked => {
                ApiErrorKind::Internal
            }
        };
        Self::new(kind, format_args!("restore the VM: {error}"))
    }
}

/// Reads the snapshot that `config` is about, and gives its devices the host side that `config`
/// asks for.
///
/// Whoever can write to the directory decides what the guest does, but nothing in there gets the
/// VMM to break its own rules: every value is checked while it is decoded, or here, or when it is
/// given to what it belongs to.
pub(crate) fn load(config: &RestoreVm, cancel: &CancelFlag) -> Result<Loaded, LoadError> {
    let state = fs::read(config.dir.join(STATE_FILE)).map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound {
            LoadError::Missing(config.dir.clone())
        } else {
            LoadError::io("read the state file")(error)
        }
    })?;
    // Another version may differ in everything else.
    let Header { version } = serde_json::from_slice(&state)?;
    if version != VERSION {
        return Err(LoadError::Version(version));
    }
    let Document { disks, mut machine } = serde_json::from_slice(&state)?;

    if !(1..=usize::from(MAX_XAPIC_VCPUS)).contains(&machine.vcpus.len()) {
        return Err(LoadError::Vcpus(machine.vcpus.len()));
    }
    machine.spec = machine.spec.with_host_side(config)?;
    let stamps = machine.spec.disks().iter().map(|disk| {
        let stamp = disks.get(&disk.id);
        let stamp = stamp.ok_or_else(|| LoadError::NoStamp(disk.id.clone()))?;
        let is_replaced = config.disks.iter().any(|other| other.id == disk.id);
        Ok(if is_replaced {
            stamp.size_only()
        } else {
            *stamp
        })
    });
    let disks = stamps.collect::<Result<_, LoadError>>()?;

    let host_mem = read_memory(config, &machine.memory, cancel)?;
    info_unlimited!("Read the snapshot in {:?}", config.dir);
    Ok(Loaded {
        machine,
        host_mem,
        disks,
    })
}

fn read_memory(
    config: &RestoreVm,
    map: &MemoryMap,
    cancel: &CancelFlag,
) -> Result<HostMemory, LoadError> {
    let backing = map.backing(GUEST_RAM_BACKING);
    let mut regions = map.regions();
    let backing = match backing {
        Some(backing) if regions.all(|(_, region)| region.backing == GUEST_RAM_BACKING) => backing,
        _ => return Err(LoadError::MemoryMap),
    };
    let page_size = memory::host_page_size();
    memory::validate_restore(&RestoreValidationInput {
        map,
        host_page_size: page_size,
        arch_min_block_size: page_size,
        max_memslots: u32::from(boot_slot_candidates().end().raw()) + 1,
        virtio_mems: &[],
        pmem_regions: &[],
        has_vfio: false,
        has_balloon: false,
        pending_retires: 0,
    })?;

    let gpa_limit = machine::gpa_limit(map).ok_or(LoadError::MemoryMap)?;

    let file =
        File::open(config.dir.join(MEMORY_FILE)).map_err(LoadError::io("open the memory file"))?;
    let actual = file.metadata().map(|metadata| metadata.len());
    let actual = actual.map_err(LoadError::io("look at the memory file"))?;
    let expected = backing.size;
    if actual != expected {
        return Err(LoadError::MemorySize { actual, expected });
    }

    let mut host_mem = HostMemory::new(gpa_limit)?;
    host_mem.realize(map)?;
    let memory = host_mem
        .backing(GUEST_RAM_BACKING)
        .expect("just created for its regions");
    let memory = memory.fd().as_fd().try_clone_to_owned();
    let memory = memory.map_err(LoadError::io("duplicate a file descriptor"))?;
    memory_file::copy_sparse(&file, &memory.into(), expected, cancel).map_err(
        |error| match error {
            CopyError::Io(error) => LoadError::io("read the memory file")(error),
            CopyError::Cancelled(cancelled) => cancelled.into(),
        },
    )?;
    Ok(host_mem)
}

#[cfg(test)]
mod tests {
    use std::{env, process};

    use memory::{BackingKind, BackingSpec, MemoryAccess, RegionKind, RegionRecord};
    use primitive::{GpaRange, RegionId};

    use super::*;
    use crate::arch::x86_64::layout::AMD_HT_HOLE_START;

    /// Reads a snapshot whose RAM is the last `size` bytes up to `last`.
    fn read_ram(size: u64, last: u64) -> Result<HostMemory, LoadError> {
        let backing = BackingSpec {
            size,
            page_size: memory::host_page_size(),
            kind: BackingKind::SealedMemfd,
        };
        let ram = RegionRecord {
            id: RegionId::new(0),
            kind: RegionKind::Ram,
            backing: GUEST_RAM_BACKING,
            backing_offset: 0,
            access: MemoryAccess::ReadWrite,
        };
        let range = GpaRange::new((last - (size - 1)).into(), last.into()).unwrap();
        let map = MemoryMap::new().add_backing(GUEST_RAM_BACKING, backing);
        let map = map.unwrap().add_region(range, ram).unwrap();

        let dir = env::temp_dir().join(format!("dbe-load-{}-{last:x}", process::id()));
        fs::create_dir_all(&dir).unwrap();
        let file = File::create(dir.join(MEMORY_FILE)).unwrap();
        file.set_len(size).unwrap();
        let config = RestoreVm {
            dir: dir.clone(),
            resume: false,
            disks: vec![],
            serial: None,
            virtio_consoles: vec![],
        };
        let result = read_memory(&config, &map, &CancelFlag::default());
        fs::remove_dir_all(&dir).unwrap();
        result
    }

    #[test]
    fn ram_where_no_vm_has_it_is_refused() {
        let size = 16 * memory::host_page_size().get();
        assert!(read_ram(size, size - 1).is_ok());
        for last in [u64::MAX, AMD_HT_HOLE_START.raw() + size - 1] {
            let result = read_ram(size, last).map(|_| ());
            assert!(
                matches!(result, Err(LoadError::MemoryMap)),
                "{last:#x}: {result:?}"
            );
        }
    }
}

//! Pure VM specification draft, immutable edits, and pre-build validation.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::time::Duration;

use api::boot::BootConfig;
use api::disk::DiskConfig;
use api::machine::ConsoleConfig;

/// Maximum supported vCPU count under xAPIC 8-bit IDs (`0..254` for vCPUs, `cpus` for IOAPIC,
/// `0xff` reserved as broadcast).
pub(crate) const MAX_VCPUS: u32 = 254;
/// Minimum guest RAM size in MiB required for x86-64 PVH boot structures and kernel loading.
pub(crate) const MIN_MEMORY_MIB: u32 = 16;
/// Maximum guest RAM size in MiB (1 TiB).
pub(crate) const MAX_MEMORY_MIB: u32 = 1_048_576;
/// Default bounded teardown wait before `Stopping` records `StoppingTimeout`.
pub(crate) const DEFAULT_STOPPING_TIMEOUT: Duration = Duration::from_secs(5);

/// Host character endpoint specification for a guest console device.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) enum ConsoleEndpointSpec {
    #[default]
    Stdio,
    Unix(PathBuf),
    Null,
}

impl ConsoleEndpointSpec {
    pub(crate) fn from_api(config: ConsoleConfig) -> Self {
        match config {
            ConsoleConfig::Stdio => Self::Stdio,
            ConsoleConfig::Unix(path) => Self::Unix(path),
        }
    }
}

impl std::fmt::Display for ConsoleEndpointSpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Stdio => f.write_str("stdio"),
            Self::Unix(path) => write!(f, "unix={}", path.display()),
            Self::Null => f.write_str("null"),
        }
    }
}

/// Direct PVH kernel boot specification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BootSourceSpec {
    pub(crate) kernel: PathBuf,
    pub(crate) cmdline: Option<String>,
    pub(crate) initrd: Option<PathBuf>,
}

impl BootSourceSpec {
    pub(crate) fn from_api(config: BootConfig) -> Self {
        Self {
            kernel: config.kernel,
            cmdline: config.cmdline,
            initrd: config.initrd,
        }
    }
}

/// Virtio-blk disk specification recorded during configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DiskSpec {
    pub(crate) id: String,
    pub(crate) path: PathBuf,
    pub(crate) read_only: bool,
    pub(crate) root: bool,
}

impl DiskSpec {
    pub(crate) fn from_api(config: DiskConfig) -> Self {
        Self {
            id: config.id,
            path: config.path,
            read_only: config.read_only,
            root: config.root,
        }
    }
}

/// Policy applied when the guest requests a system reset.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum RebootPolicy {
    /// Tear down the VM and exit the VMM process cleanly.
    #[default]
    Exit,
}

/// Errors produced when editing or validating a [`VmSpecDraft`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub(crate) enum SpecError {
    #[error("vCPU count {0} out of range (expected 1..={MAX_VCPUS})")]
    InvalidCpuCount(u32),
    #[error("memory size {0} MiB out of range (expected {MIN_MEMORY_MIB}..={MAX_MEMORY_MIB})")]
    InvalidMemoryMib(u32),
    #[error("boot kernel path must be configured and non-empty")]
    MissingBootKernel,
    #[error("boot initrd path must be non-empty when specified")]
    EmptyInitrdPath,
    #[error("console unix socket path must be non-empty")]
    EmptyConsoleUnixPath,
    #[error("multiple console slots cannot share stdio")]
    DuplicateStdioEndpoint,
    #[error("disk id must be non-empty")]
    EmptyDiskId,
    #[error("disk path for '{0}' must be non-empty")]
    EmptyDiskPath(String),
    #[error("duplicate disk id '{0}'")]
    DuplicateDiskId(String),
    #[error("{0}")]
    Unsupported(&'static str),
}

/// Mutable-by-replacement configuration draft accumulated during `Vmm::Configuring`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct VmSpecDraft {
    pub(crate) cpus: u32,
    pub(crate) memory_mib: u32,
    pub(crate) serial: ConsoleEndpointSpec,
    pub(crate) virtio_console: ConsoleEndpointSpec,
    pub(crate) boot: Option<BootSourceSpec>,
    pub(crate) disks: Vec<DiskSpec>,
    pub(crate) reboot_policy: RebootPolicy,
    pub(crate) error_hold: bool,
    pub(crate) stopping_timeout: Option<Duration>,
}

impl Default for VmSpecDraft {
    fn default() -> Self {
        Self {
            cpus: 1,
            memory_mib: 128,
            serial: ConsoleEndpointSpec::Stdio,
            virtio_console: ConsoleEndpointSpec::Null,
            boot: None,
            disks: Vec::new(),
            reboot_policy: RebootPolicy::Exit,
            error_hold: false,
            stopping_timeout: Some(DEFAULT_STOPPING_TIMEOUT),
        }
    }
}

impl VmSpecDraft {
    pub(crate) fn with_cpus(&self, cpus: u32) -> Result<Self, SpecError> {
        if !(1..=MAX_VCPUS).contains(&cpus) {
            return Err(SpecError::InvalidCpuCount(cpus));
        }
        let mut next = self.clone();
        next.cpus = cpus;
        Ok(next)
    }

    pub(crate) fn with_memory_mib(&self, memory_mib: u32) -> Result<Self, SpecError> {
        if !(MIN_MEMORY_MIB..=MAX_MEMORY_MIB).contains(&memory_mib) {
            return Err(SpecError::InvalidMemoryMib(memory_mib));
        }
        let mut next = self.clone();
        next.memory_mib = memory_mib;
        Ok(next)
    }

    pub(crate) fn with_serial(&self, serial: ConsoleEndpointSpec) -> Result<Self, SpecError> {
        if let ConsoleEndpointSpec::Unix(path) = &serial
            && path.as_os_str().is_empty()
        {
            return Err(SpecError::EmptyConsoleUnixPath);
        }
        let mut next = self.clone();
        next.serial = serial;
        Ok(next)
    }

    pub(crate) fn with_boot(&self, boot: BootSourceSpec) -> Result<Self, SpecError> {
        if boot.kernel.as_os_str().is_empty() {
            return Err(SpecError::MissingBootKernel);
        }
        if let Some(initrd) = &boot.initrd
            && initrd.as_os_str().is_empty()
        {
            return Err(SpecError::EmptyInitrdPath);
        }
        let mut next = self.clone();
        next.boot = Some(boot);
        Ok(next)
    }

    pub(crate) fn with_added_disk(&self, disk: DiskSpec) -> Result<Self, SpecError> {
        if disk.id.is_empty() {
            return Err(SpecError::EmptyDiskId);
        }
        if disk.path.as_os_str().is_empty() {
            return Err(SpecError::EmptyDiskPath(disk.id));
        }
        if self.disks.iter().any(|existing| existing.id == disk.id) {
            return Err(SpecError::DuplicateDiskId(disk.id));
        }
        let mut next = self.clone();
        next.disks.push(disk);
        Ok(next)
    }

    /// Validates all cross-field invariants and issues an immutable [`ValidatedVmSpec`].
    pub(crate) fn validate(&self) -> Result<ValidatedVmSpec, SpecError> {
        if !(1..=MAX_VCPUS).contains(&self.cpus) {
            return Err(SpecError::InvalidCpuCount(self.cpus));
        }
        if !(MIN_MEMORY_MIB..=MAX_MEMORY_MIB).contains(&self.memory_mib) {
            return Err(SpecError::InvalidMemoryMib(self.memory_mib));
        }
        if matches!(
            (&self.serial, &self.virtio_console),
            (ConsoleEndpointSpec::Stdio, ConsoleEndpointSpec::Stdio)
        ) {
            return Err(SpecError::DuplicateStdioEndpoint);
        }
        for endpoint in [&self.serial, &self.virtio_console] {
            if let ConsoleEndpointSpec::Unix(path) = endpoint
                && path.as_os_str().is_empty()
            {
                return Err(SpecError::EmptyConsoleUnixPath);
            }
        }
        let Some(boot) = self.boot.clone() else {
            return Err(SpecError::MissingBootKernel);
        };
        if boot.kernel.as_os_str().is_empty() {
            return Err(SpecError::MissingBootKernel);
        }
        if let Some(initrd) = &boot.initrd
            && initrd.as_os_str().is_empty()
        {
            return Err(SpecError::EmptyInitrdPath);
        }
        let mut seen_disks = BTreeSet::new();
        for disk in &self.disks {
            if disk.id.is_empty() {
                return Err(SpecError::EmptyDiskId);
            }
            if disk.path.as_os_str().is_empty() {
                return Err(SpecError::EmptyDiskPath(disk.id.clone()));
            }
            if !seen_disks.insert(disk.id.as_str()) {
                return Err(SpecError::DuplicateDiskId(disk.id.clone()));
            }
        }
        if !self.disks.is_empty() {
            return Err(SpecError::Unsupported("virtio-blk is not yet implemented"));
        }

        Ok(ValidatedVmSpec {
            cpus: u8::try_from(self.cpus).expect("validated cpu count fits in u8"),
            memory_bytes: u64::from(self.memory_mib) * 1024 * 1024,
            serial: self.serial.clone(),
            boot,
            reboot_policy: self.reboot_policy,
            error_hold: self.error_hold,
            stopping_timeout: self.stopping_timeout,
        })
    }
}

/// Validated, immutable VM specification required to assemble a machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ValidatedVmSpec {
    pub(crate) cpus: u8,
    pub(crate) memory_bytes: u64,
    pub(crate) serial: ConsoleEndpointSpec,
    pub(crate) boot: BootSourceSpec,
    pub(crate) reboot_policy: RebootPolicy,
    pub(crate) error_hold: bool,
    pub(crate) stopping_timeout: Option<Duration>,
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::{
        BootSourceSpec, ConsoleEndpointSpec, DiskSpec, MAX_VCPUS, MIN_MEMORY_MIB, SpecError,
        VmSpecDraft,
    };

    fn base_boot() -> BootSourceSpec {
        BootSourceSpec {
            kernel: PathBuf::from("/vmlinux"),
            cmdline: Some("console=ttyS0".to_owned()),
            initrd: None,
        }
    }

    #[test]
    fn validates_minimal_pvh_spec() {
        let draft = VmSpecDraft::default()
            .with_cpus(2)
            .unwrap()
            .with_memory_mib(256)
            .unwrap()
            .with_boot(base_boot())
            .unwrap();
        let validated = draft.validate().unwrap();
        assert_eq!(validated.cpus, 2);
        assert_eq!(validated.memory_bytes, 256 * 1024 * 1024);
    }

    #[test]
    fn rejects_invalid_bounds_and_missing_boot() {
        let draft = VmSpecDraft::default();
        assert_eq!(draft.with_cpus(0), Err(SpecError::InvalidCpuCount(0)));
        assert_eq!(
            draft.with_cpus(MAX_VCPUS + 1),
            Err(SpecError::InvalidCpuCount(MAX_VCPUS + 1))
        );
        assert_eq!(
            draft.with_memory_mib(MIN_MEMORY_MIB - 1),
            Err(SpecError::InvalidMemoryMib(MIN_MEMORY_MIB - 1))
        );
        assert_eq!(draft.validate(), Err(SpecError::MissingBootKernel));
    }

    #[test]
    fn rejects_duplicate_stdio_and_duplicate_or_unsupported_disks() {
        let mut draft = VmSpecDraft::default().with_boot(base_boot()).unwrap();
        draft.virtio_console = ConsoleEndpointSpec::Stdio;
        assert_eq!(draft.validate(), Err(SpecError::DuplicateStdioEndpoint));

        let draft = VmSpecDraft::default()
            .with_boot(base_boot())
            .unwrap()
            .with_added_disk(DiskSpec {
                id: "rootfs".to_owned(),
                path: PathBuf::from("/rootfs.ext4"),
                read_only: true,
                root: true,
            })
            .unwrap();
        assert_eq!(
            draft.with_added_disk(DiskSpec {
                id: "rootfs".to_owned(),
                path: PathBuf::from("/other.ext4"),
                read_only: false,
                root: false,
            }),
            Err(SpecError::DuplicateDiskId("rootfs".to_owned()))
        );
        assert_eq!(
            draft.validate(),
            Err(SpecError::Unsupported("virtio-blk is not yet implemented"))
        );
    }
}

//! Pure machine configuration accumulated while the VMM is `Configuring`.

use std::num::NonZeroU8;
use std::path::PathBuf;

use api::boot::BootConfig;
use api::disk::DiskConfig;
use api::machine::ConsoleConfig;
use api::{ApiError, ApiErrorKind};
use primitive::Pow2;

use crate::arch::x86_64::acpi::MAX_XAPIC_VCPUS;
use crate::arch::x86_64::memory::plan_guest_ram;
use crate::machine::MachineConfig;

const MIB: u64 = 1 << 20;

/// Guest RAM used when the configuration does not set it.
const DEFAULT_MEM_SIZE: u64 = 128 * MIB;

/// Kernel command line used when the boot source does not set one.
const DEFAULT_CMDLINE: &str = "console=ttyS0 reboot=k panic=1";

/// Direct kernel boot source.
#[derive(Debug, Clone, PartialEq, Eq)]
struct BootSource {
    kernel: PathBuf,
    cmdline: String,
}

/// Validated machine configuration.
///
/// Every edit validates its input and returns a new value, so a rejected edit leaves the current
/// configuration untouched. Edits do no I/O: whether the kernel image exists is only known when
/// the machine is built.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct VmConfig {
    vcpu_count: NonZeroU8,
    mem_size: u64,
    boot: Option<BootSource>,
}

impl Default for VmConfig {
    fn default() -> Self {
        Self {
            vcpu_count: NonZeroU8::MIN,
            mem_size: DEFAULT_MEM_SIZE,
            boot: None,
        }
    }
}

fn invalid(message: impl std::fmt::Display) -> ApiError {
    ApiError::new(ApiErrorKind::InvalidArgument, message)
}

fn unsupported(message: &str) -> ApiError {
    ApiError::new(ApiErrorKind::Unsupported, message)
}

impl VmConfig {
    pub(crate) fn with_cpus(&self, cpus: u32) -> Result<Self, ApiError> {
        let vcpu_count = u8::try_from(cpus)
            .ok()
            .filter(|&count| count <= MAX_XAPIC_VCPUS)
            .and_then(NonZeroU8::new)
            .ok_or_else(|| invalid(format_args!("cpus must be in 1..={MAX_XAPIC_VCPUS}")))?;
        Ok(Self {
            vcpu_count,
            ..self.clone()
        })
    }

    /// Sets guest RAM to `mib` MiB, checking it against the guest RAM layout on `page`-sized host
    /// pages.
    pub(crate) fn with_memory_mib(&self, mib: u32, page: Pow2) -> Result<Self, ApiError> {
        let mem_size = u64::from(mib) * MIB;
        plan_guest_ram(mem_size, page).map_err(invalid)?;
        Ok(Self {
            mem_size,
            ..self.clone()
        })
    }

    pub(crate) fn with_console(&self, console: &ConsoleConfig) -> Result<Self, ApiError> {
        match console {
            ConsoleConfig::Stdio => Ok(self.clone()),
            ConsoleConfig::Unix(_) => {
                Err(unsupported("unix socket consoles are not supported yet"))
            }
        }
    }

    pub(crate) fn with_boot(&self, boot: BootConfig) -> Result<Self, ApiError> {
        if boot.initrd.is_some() {
            return Err(unsupported("initrd is not supported yet"));
        }
        let boot = BootSource {
            kernel: boot.kernel,
            cmdline: boot.cmdline.unwrap_or_else(|| DEFAULT_CMDLINE.to_owned()),
        };
        Ok(Self {
            boot: Some(boot),
            ..self.clone()
        })
    }

    pub(crate) fn with_disk(&self, _disk: &DiskConfig) -> Result<Self, ApiError> {
        Err(unsupported("disks are not supported yet"))
    }

    /// Returns the parameters to build the machine with; a boot source is required.
    pub(crate) fn machine(&self) -> Result<MachineConfig<'_>, ApiError> {
        let boot = self.boot.as_ref().ok_or_else(|| {
            ApiError::new(ApiErrorKind::InvalidState, "boot source is not configured")
        })?;
        Ok(MachineConfig {
            vcpu_count: self.vcpu_count,
            mem_size: self.mem_size,
            kernel: &boot.kernel,
            cmdline: &boot.cmdline,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    const PAGE: Pow2 = Pow2::new(4096).unwrap();

    fn kind<T>(result: Result<T, ApiError>) -> ApiErrorKind {
        result.err().expect("edit should be rejected").kind()
    }

    #[test]
    fn cpus_are_bounded_by_the_madt() {
        let config = VmConfig::default();
        for cpus in [0, 255, 256, u32::MAX] {
            assert_eq!(kind(config.with_cpus(cpus)), ApiErrorKind::InvalidArgument);
        }
        for cpus in [1, 4, 254] {
            let config = config.with_cpus(cpus).unwrap();
            assert_eq!(u32::from(config.vcpu_count.get()), cpus);
        }
    }

    #[test]
    fn memory_follows_the_guest_ram_layout() {
        let config = VmConfig::default();
        for mib in [0, 15] {
            assert_eq!(
                kind(config.with_memory_mib(mib, PAGE)),
                ApiErrorKind::InvalidArgument
            );
        }
        let huge_page = Pow2::new(1 << 30).unwrap();
        assert_eq!(
            kind(config.with_memory_mib(512, huge_page)),
            ApiErrorKind::InvalidArgument
        );
        assert_eq!(config.with_memory_mib(16, PAGE).unwrap().mem_size, 16 * MIB);
    }

    #[test]
    fn backends_without_a_device_model_are_unsupported() {
        let config = VmConfig::default();
        assert_eq!(
            config.with_console(&ConsoleConfig::Stdio),
            Ok(config.clone())
        );
        let unix = ConsoleConfig::Unix("/run/console.sock".into());
        assert_eq!(kind(config.with_console(&unix)), ApiErrorKind::Unsupported);
        let disk = DiskConfig {
            id: "rootfs".into(),
            path: "/rootfs.ext4".into(),
            read_only: false,
            root: true,
        };
        assert_eq!(kind(config.with_disk(&disk)), ApiErrorKind::Unsupported);
        let boot = BootConfig {
            kernel: "/vmlinux".into(),
            cmdline: None,
            initrd: Some("/initrd.img".into()),
        };
        assert_eq!(kind(config.with_boot(boot)), ApiErrorKind::Unsupported);
    }

    #[test]
    fn the_machine_needs_a_boot_source() {
        let config = VmConfig::default();
        assert_eq!(kind(config.machine()), ApiErrorKind::InvalidState);

        let boot = BootConfig {
            kernel: "/vmlinux".into(),
            cmdline: None,
            initrd: None,
        };
        let config = config.with_cpus(2).unwrap().with_boot(boot).unwrap();
        let machine = config.machine().unwrap();
        assert_eq!(machine.vcpu_count.get(), 2);
        assert_eq!(machine.mem_size, DEFAULT_MEM_SIZE);
        assert_eq!(machine.kernel, Path::new("/vmlinux"));
        assert_eq!(machine.cmdline, DEFAULT_CMDLINE);
    }
}

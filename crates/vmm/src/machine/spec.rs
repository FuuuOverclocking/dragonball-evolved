//! Machine description: edited as a draft while `Configuring`, checked into a spec to build.

use std::num::NonZeroU8;
use std::path::{Path, PathBuf};

use api::boot::BootConfig;
use api::disk::DiskConfig;
use api::machine::ConsoleConfig;
use api::{ApiError, ApiErrorKind};

use crate::arch::x86_64::acpi::MAX_XAPIC_VCPUS;
use crate::arch::x86_64::memory::{LayoutError, plan_guest_ram};
use crate::host::HostCapabilities;

const MIB: u64 = 1 << 20;

/// vCPUs used when the draft does not set them.
const DEFAULT_CPUS: u32 = 1;

/// Guest RAM used when the draft does not set it.
const DEFAULT_MEMORY_MIB: u32 = 128;

/// Kernel command line used when the boot source does not set one.
const DEFAULT_CMDLINE: &str = "console=ttyS0 reboot=k panic=1";

/// Machine description accumulated by configuration edits.
///
/// Edits only record values. Nothing is checked against the host or across fields until
/// [`MachineSpec::from_draft`], so edits to different fields can arrive in any order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct MachineSpecDraft {
    pub cpus: Option<u32>,
    pub memory_mib: Option<u32>,
    pub console: Option<ConsoleConfig>,
    pub boot: Option<BootConfig>,
    pub disks: Vec<DiskConfig>,
}

/// Complete, checked description of the machine to build.
///
/// Fields are private: every value satisfies [`MachineSpec::check`] against the host it was
/// produced for. Runtime changes to a machine will likewise produce a new, checked spec rather
/// than edit this one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MachineSpec {
    vcpu_count: NonZeroU8,
    mem_size: u64,
    kernel: PathBuf,
    cmdline: String,
}

/// Why a draft does not describe a machine this VMM can build on this host.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub(crate) enum SpecError {
    #[error("boot source is not configured")]
    MissingBoot,
    #[error("{0} is not supported yet")]
    Unsupported(&'static str),
    #[error("cpus must be in 1..={max}, got {cpus}")]
    Cpus { cpus: u32, max: u8 },
    #[error("memory_mib {mib}: {source}")]
    Memory { mib: u64, source: LayoutError },
}

impl From<SpecError> for ApiError {
    fn from(error: SpecError) -> Self {
        let kind = match error {
            SpecError::MissingBoot => ApiErrorKind::InvalidState,
            SpecError::Unsupported(_) => ApiErrorKind::Unsupported,
            SpecError::Cpus { .. } | SpecError::Memory { .. } => ApiErrorKind::InvalidArgument,
        };
        ApiError::new(kind, error)
    }
}

impl MachineSpec {
    /// Fills in defaults for what `draft` leaves unset and checks the result against `host`.
    pub(crate) fn from_draft(
        draft: &MachineSpecDraft,
        host: &HostCapabilities,
    ) -> Result<Self, SpecError> {
        if let Some(ConsoleConfig::Unix(_)) = draft.console {
            return Err(SpecError::Unsupported("unix socket console"));
        }
        if !draft.disks.is_empty() {
            return Err(SpecError::Unsupported("disks"));
        }
        let boot = draft.boot.as_ref().ok_or(SpecError::MissingBoot)?;
        if boot.initrd.is_some() {
            return Err(SpecError::Unsupported("initrd"));
        }

        let cpus = draft.cpus.unwrap_or(DEFAULT_CPUS);
        let vcpu_count =
            u8::try_from(cpus)
                .ok()
                .and_then(NonZeroU8::new)
                .ok_or(SpecError::Cpus {
                    cpus,
                    max: MAX_XAPIC_VCPUS,
                })?;
        let spec = Self {
            vcpu_count,
            mem_size: u64::from(draft.memory_mib.unwrap_or(DEFAULT_MEMORY_MIB)) * MIB,
            kernel: boot.kernel.clone(),
            cmdline: boot
                .cmdline
                .clone()
                .unwrap_or_else(|| DEFAULT_CMDLINE.to_owned()),
        };
        spec.check(host)?;
        Ok(spec)
    }

    /// Invariants every spec satisfies against `host`, however it was produced.
    fn check(&self, host: &HostCapabilities) -> Result<(), SpecError> {
        if self.vcpu_count.get() > MAX_XAPIC_VCPUS {
            return Err(SpecError::Cpus {
                cpus: self.vcpu_count.get().into(),
                max: MAX_XAPIC_VCPUS,
            });
        }
        plan_guest_ram(self.mem_size, host.page_size).map_err(|source| SpecError::Memory {
            mib: self.mem_size / MIB,
            source,
        })?;
        Ok(())
    }

    pub(crate) fn vcpu_count(&self) -> NonZeroU8 {
        self.vcpu_count
    }

    pub(crate) fn mem_size(&self) -> u64 {
        self.mem_size
    }

    pub(crate) fn kernel(&self) -> &Path {
        &self.kernel
    }

    pub(crate) fn cmdline(&self) -> &str {
        &self.cmdline
    }
}

#[cfg(test)]
mod tests {
    use primitive::Pow2;

    use super::*;

    const HOST: HostCapabilities = HostCapabilities {
        page_size: Pow2::new(4096).unwrap(),
    };

    fn bootable() -> MachineSpecDraft {
        MachineSpecDraft {
            boot: Some(BootConfig {
                kernel: "/vmlinux".into(),
                cmdline: None,
                initrd: None,
            }),
            ..Default::default()
        }
    }

    fn spec(draft: &MachineSpecDraft) -> Result<MachineSpec, SpecError> {
        MachineSpec::from_draft(draft, &HOST)
    }

    #[test]
    fn defaults_fill_what_the_draft_leaves_unset() {
        let spec = spec(&bootable()).unwrap();
        assert_eq!(spec.vcpu_count().get(), 1);
        assert_eq!(spec.mem_size(), 128 * MIB);
        assert_eq!(spec.kernel(), Path::new("/vmlinux"));
        assert_eq!(spec.cmdline(), DEFAULT_CMDLINE);
    }

    #[test]
    fn a_draft_without_a_boot_source_is_incomplete() {
        assert_eq!(
            spec(&MachineSpecDraft::default()),
            Err(SpecError::MissingBoot)
        );
    }

    #[test]
    fn cpus_are_bounded_by_the_madt() {
        for cpus in [0, 255, 256, u32::MAX] {
            let draft = MachineSpecDraft {
                cpus: Some(cpus),
                ..bootable()
            };
            assert_eq!(spec(&draft), Err(SpecError::Cpus { cpus, max: 254 }));
        }
        for cpus in [1, 4, 254] {
            let draft = MachineSpecDraft {
                cpus: Some(cpus),
                ..bootable()
            };
            assert_eq!(u32::from(spec(&draft).unwrap().vcpu_count().get()), cpus);
        }
    }

    #[test]
    fn memory_must_fit_the_guest_ram_layout_on_this_host() {
        for mib in [0, 15] {
            let draft = MachineSpecDraft {
                memory_mib: Some(mib),
                ..bootable()
            };
            assert!(matches!(spec(&draft), Err(SpecError::Memory { .. })));
        }
        let huge_pages = HostCapabilities {
            page_size: Pow2::new(1 << 30).unwrap(),
        };
        let draft = MachineSpecDraft {
            memory_mib: Some(512),
            ..bootable()
        };
        assert!(matches!(
            MachineSpec::from_draft(&draft, &huge_pages),
            Err(SpecError::Memory { .. })
        ));
        assert_eq!(spec(&draft).unwrap().mem_size(), 512 * MIB);
    }

    #[test]
    fn backends_without_a_device_model_are_unsupported() {
        let unix = MachineSpecDraft {
            console: Some(ConsoleConfig::Unix("/run/console.sock".into())),
            ..bootable()
        };
        let disk = MachineSpecDraft {
            disks: vec![DiskConfig {
                id: "rootfs".into(),
                path: "/rootfs.ext4".into(),
                read_only: false,
                root: true,
            }],
            ..bootable()
        };
        let mut initrd = bootable();
        initrd.boot.as_mut().unwrap().initrd = Some("/initrd.img".into());
        for draft in [unix, disk, initrd] {
            assert!(matches!(spec(&draft), Err(SpecError::Unsupported(_))));
        }
        let stdio = MachineSpecDraft {
            console: Some(ConsoleConfig::Stdio),
            ..bootable()
        };
        assert!(spec(&stdio).is_ok());
    }
}

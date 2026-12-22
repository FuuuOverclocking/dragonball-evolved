//! Machine description: edited as a draft while `Configuring`, checked into a spec to build.

use std::collections::BTreeSet;
use std::num::NonZeroU8;
use std::path::{Path, PathBuf};

use api::boot::BootConfig;
use api::disk::DiskConfig;
use api::machine::ConsoleConfig;
use api::{ApiError, ApiErrorKind};

use crate::arch::x86_64::acpi::MAX_XAPIC_VCPUS;
use crate::arch::x86_64::memory::{LayoutError, plan_guest_ram};
use crate::devices::pci::Placement;
use crate::host::HostCapabilities;

const MIB: u64 = 1 << 20;

/// Device numbers on PCI bus 0 besides the one of the host bridge.
const MAX_DISKS: usize = 31;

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
    /// Includes the root device, if a disk is it.
    cmdline: String,
    disks: Vec<DiskConfig>,
    /// Of all disks, because Linux names those on the root bus first.
    disk_placement: Placement,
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
    #[error("at most {MAX_DISKS} disks are supported, got {0}")]
    TooManyDisks(usize),
    #[error("disk id {0:?} is used more than once")]
    DuplicateDisk(String),
    #[error("only one disk can be the root device")]
    MultipleRoots,
}

impl From<SpecError> for ApiError {
    fn from(error: SpecError) -> Self {
        let kind = match error {
            SpecError::MissingBoot => ApiErrorKind::InvalidState,
            SpecError::Unsupported(_) => ApiErrorKind::Unsupported,
            SpecError::Cpus { .. }
            | SpecError::Memory { .. }
            | SpecError::TooManyDisks(_)
            | SpecError::DuplicateDisk(_)
            | SpecError::MultipleRoots => ApiErrorKind::InvalidArgument,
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
        let mut cmdline = boot
            .cmdline
            .clone()
            .unwrap_or_else(|| DEFAULT_CMDLINE.to_owned());
        if let Some(root) = root_params(&draft.disks)? {
            cmdline = format!("{cmdline} {root}");
        }
        let spec = Self {
            vcpu_count,
            mem_size: u64::from(draft.memory_mib.unwrap_or(DEFAULT_MEMORY_MIB)) * MIB,
            kernel: boot.kernel.clone(),
            cmdline,
            disks: draft.disks.clone(),
            disk_placement: Placement::RootBus,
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
        if self.disks.len() > MAX_DISKS {
            return Err(SpecError::TooManyDisks(self.disks.len()));
        }
        let mut ids = BTreeSet::new();
        for disk in &self.disks {
            if !ids.insert(&disk.id) {
                return Err(SpecError::DuplicateDisk(disk.id.clone()));
            }
        }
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

    pub(crate) fn disks(&self) -> &[DiskConfig] {
        &self.disks
    }

    pub(crate) fn disk_placement(&self) -> Placement {
        self.disk_placement
    }

    /// Returns how many root ports the machine has.
    pub(crate) fn root_ports(&self) -> u8 {
        match self.disk_placement {
            Placement::RootBus => 0,
            Placement::BehindPort => self.disks.len() as u8,
        }
    }

    /// Puts each disk behind a root port of its own.
    #[cfg(test)]
    pub(crate) fn with_disks_behind_ports(self) -> Self {
        Self {
            disk_placement: Placement::BehindPort,
            ..self
        }
    }
}

/// Returns the kernel parameters that choose the root device, if one of `disks` is it.
fn root_params(disks: &[DiskConfig]) -> Result<Option<String>, SpecError> {
    let mut roots = disks.iter().enumerate().filter(|(_, disk)| disk.root);
    let Some((index, disk)) = roots.next() else {
        return Ok(None);
    };
    if roots.next().is_some() {
        return Err(SpecError::MultipleRoots);
    }
    let mode = if disk.read_only { "ro" } else { "rw" };
    Ok(Some(format!("root=/dev/{} {mode}", disk_name(index))))
}

/// Returns the name Linux gives the disk it finds at position `index`: `vda` to `vdz`, then `vdaa`.
fn disk_name(index: usize) -> String {
    let letter = |n: usize| char::from(b'a' + (n % 26) as u8);
    match index.checked_sub(26) {
        None => format!("vd{}", letter(index)),
        Some(rest) => format!("vd{}{}", letter(rest / 26), letter(rest)),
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
        let mut initrd = bootable();
        initrd.boot.as_mut().unwrap().initrd = Some("/initrd.img".into());
        for draft in [unix, initrd] {
            assert!(matches!(spec(&draft), Err(SpecError::Unsupported(_))));
        }
        let stdio = MachineSpecDraft {
            console: Some(ConsoleConfig::Stdio),
            ..bootable()
        };
        assert!(spec(&stdio).is_ok());
    }

    fn disk(id: &str, read_only: bool, root: bool) -> DiskConfig {
        DiskConfig {
            id: id.into(),
            path: "/disk".into(),
            read_only,
            root,
        }
    }

    #[test]
    fn the_root_disk_is_named_on_the_command_line() {
        let mut draft = bootable();
        draft.disks = vec![disk("data", false, false)];
        assert_eq!(spec(&draft).unwrap().cmdline(), DEFAULT_CMDLINE);

        draft.disks.push(disk("root", true, true));
        let expected = format!("{DEFAULT_CMDLINE} root=/dev/vdb ro");
        assert_eq!(spec(&draft).unwrap().cmdline(), expected);

        draft.disks.push(disk("other-root", false, true));
        assert_eq!(spec(&draft), Err(SpecError::MultipleRoots));
    }

    #[test]
    fn disks_are_named_like_linux_does() {
        for (index, name) in [(0, "vda"), (25, "vdz"), (26, "vdaa"), (30, "vdae")] {
            assert_eq!(disk_name(index), name);
        }
    }

    #[test]
    fn disks_need_distinct_ids_and_a_place_on_the_bus() {
        let mut draft = bootable();
        draft.disks = (0..MAX_DISKS)
            .map(|index| disk(&index.to_string(), false, false))
            .collect();
        assert_eq!(spec(&draft).unwrap().disks().len(), MAX_DISKS);

        draft.disks[1].id = "0".into();
        assert_eq!(spec(&draft), Err(SpecError::DuplicateDisk("0".into())));
        draft.disks.push(disk("last", false, false));
        assert_eq!(spec(&draft), Err(SpecError::TooManyDisks(MAX_DISKS + 1)));
    }
}

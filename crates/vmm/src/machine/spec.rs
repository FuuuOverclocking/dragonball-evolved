//! Machine description: edited as a draft while `Configuring`, checked into a spec to build.

use std::collections::BTreeSet;
use std::io;
use std::num::NonZeroU8;
use std::path::{self, Path, PathBuf};

use api::boot::BootConfig;
use api::console::{
    ConsoleConfig, ConsoleDevice, EndpointConfig, SerialConfig, VirtioConsoleConfig,
};
use api::disk::DiskConfig;
use api::snapshot::{RestoreDisk, RestoreVm};
use api::{ApiError, ApiErrorKind};
use serde::{Deserialize, Serialize};

use crate::arch::x86_64::acpi::MAX_XAPIC_VCPUS;
use crate::arch::x86_64::memory::{LayoutError, plan_guest_ram};
use crate::devices::pci::Placement;
use crate::host::HostCapabilities;

const MIB: u64 = 1 << 20;

/// Device numbers on PCI bus 0 besides the one of the host bridge. Every disk and every virtio
/// console takes one.
const MAX_VIRTIO_DEVICES: usize = 31;

/// Linux has only `hvc0` to `hvc7` (`HVC_ALLOC_TTY_ADAPTERS`).
const MAX_VIRTIO_CONSOLES: usize = 8;

/// vCPUs used when the draft does not set them.
const DEFAULT_CPUS: u32 = 1;

/// Guest RAM used when the draft does not set it.
const DEFAULT_MEMORY_MIB: u32 = 128;

/// Kernel command line used when the boot source does not set one. Nothing in it depends on the
/// devices of the machine: whoever wants the kernel to use one has to say so.
const DEFAULT_CMDLINE: &str = "reboot=k panic=1";

/// ID of the virtio console that [`MachineSpecDraft::console`] stands for.
const SHORT_FORM_ID: &str = "console";

/// Machine description accumulated by configuration edits.
///
/// Edits only record values. Nothing is checked against the host or across fields until
/// [`MachineSpec::from_draft`], so edits to different fields can arrive in any order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct MachineSpecDraft {
    pub cpus: Option<u32>,
    pub memory_mib: Option<u32>,
    pub boot: Option<BootConfig>,
    pub disks: Vec<DiskConfig>,
    pub serial: Option<SerialConfig>,
    pub virtio_consoles: Vec<VirtioConsoleConfig>,
    /// Short form of one more console.
    pub console: Option<ConsoleConfig>,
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
    devices: DeviceSpec,
}

/// The devices of a machine, with their host side, which the guest does not find out about.
///
/// A snapshot has it too, so its form is part of the format of snapshots.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct DeviceSpec {
    disks: Vec<Disk>,
    /// Of all disks, because Linux names those on the root bus first.
    disk_placement: Placement,
    /// The host side of the serial port, if there is one.
    serial: Option<Endpoint>,
    virtio_consoles: Vec<VirtioConsole>,
}

/// A disk and the file behind it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Disk {
    pub id: String,
    pub path: PathBuf,
    pub read_only: bool,
}

impl From<&DiskConfig> for Disk {
    fn from(config: &DiskConfig) -> Self {
        Self {
            id: config.id.clone(),
            path: config.path.clone(),
            read_only: config.read_only,
        }
    }
}

/// A virtio console and its host side.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct VirtioConsole {
    pub id: String,
    pub endpoint: Endpoint,
}

impl TryFrom<&VirtioConsoleConfig> for VirtioConsole {
    type Error = SpecError;

    fn try_from(config: &VirtioConsoleConfig) -> Result<Self, SpecError> {
        Ok(Self {
            id: config.id.clone(),
            endpoint: Endpoint::try_from(&config.endpoint)?,
        })
    }
}

/// Host side of a character device.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Endpoint {
    Stdio,
    Null,
    File(PathBuf),
}

impl TryFrom<&EndpointConfig> for Endpoint {
    type Error = SpecError;

    fn try_from(config: &EndpointConfig) -> Result<Self, SpecError> {
        match config {
            EndpointConfig::Stdio {} => Ok(Self::Stdio),
            EndpointConfig::Null {} => Ok(Self::Null),
            EndpointConfig::File { path } => Ok(Self::File(path.clone())),
            EndpointConfig::Unix { .. } => {
                Err(SpecError::Unsupported("a console on a Unix socket"))
            }
        }
    }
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
    #[error("at most {MAX_VIRTIO_DEVICES} disks and virtio consoles are supported, got {0}")]
    TooManyVirtioDevices(usize),
    #[error("at most {MAX_VIRTIO_CONSOLES} virtio consoles are supported, got {0}")]
    TooManyVirtioConsoles(usize),
    #[error("disk id {0:?} is used more than once")]
    DuplicateDisk(String),
    #[error("the serial port is described by both `serial` and `console`")]
    DuplicateSerial,
    #[error("virtio console id {0:?} is used more than once")]
    DuplicateVirtioConsole(String),
    #[error("only one device can use stdio")]
    SharedStdio,
    #[error("the saved VM has no disk {0:?}")]
    NoSuchDisk(String),
    #[error("the saved VM has no serial port")]
    NoSerial,
    #[error("the saved VM has no virtio console {0:?}")]
    NoSuchVirtioConsole(String),
}

impl From<SpecError> for ApiError {
    fn from(error: SpecError) -> Self {
        let kind = match error {
            SpecError::MissingBoot => ApiErrorKind::InvalidState,
            SpecError::Unsupported(_) => ApiErrorKind::Unsupported,
            SpecError::Cpus { .. }
            | SpecError::Memory { .. }
            | SpecError::TooManyVirtioDevices(_)
            | SpecError::TooManyVirtioConsoles(_)
            | SpecError::DuplicateDisk(_)
            | SpecError::DuplicateSerial
            | SpecError::DuplicateVirtioConsole(_)
            | SpecError::SharedStdio
            | SpecError::NoSuchDisk(_)
            | SpecError::NoSerial
            | SpecError::NoSuchVirtioConsole(_) => ApiErrorKind::InvalidArgument,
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
        let cmdline = boot.cmdline.as_deref().unwrap_or(DEFAULT_CMDLINE);
        let (serial, virtio_consoles) = consoles(draft)?;
        let spec = Self {
            vcpu_count,
            mem_size: u64::from(draft.memory_mib.unwrap_or(DEFAULT_MEMORY_MIB)) * MIB,
            kernel: boot.kernel.clone(),
            cmdline: cmdline.to_owned(),
            devices: DeviceSpec {
                disks: draft.disks.iter().map(Disk::from).collect(),
                disk_placement: Placement::RootBus,
                serial: serial.map(TryInto::try_into).transpose()?,
                virtio_consoles: virtio_consoles
                    .iter()
                    .map(VirtioConsole::try_from)
                    .collect::<Result<_, _>>()?,
            },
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
        self.devices.check()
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

    pub(crate) fn devices(&self) -> &DeviceSpec {
        &self.devices
    }

    /// Puts each disk behind a root port of its own.
    #[cfg(test)]
    pub(crate) fn with_disks_behind_ports(self) -> Self {
        let devices = DeviceSpec {
            disk_placement: Placement::BehindPort,
            ..self.devices
        };
        Self { devices, ..self }
    }
}

impl DeviceSpec {
    /// Invariants of the devices that a machine can have, whatever the host.
    pub(crate) fn check(&self) -> Result<(), SpecError> {
        if self.virtio_consoles.len() > MAX_VIRTIO_CONSOLES {
            return Err(SpecError::TooManyVirtioConsoles(self.virtio_consoles.len()));
        }
        let virtio_devices = self.disks.len() + self.virtio_consoles.len();
        if virtio_devices > MAX_VIRTIO_DEVICES {
            return Err(SpecError::TooManyVirtioDevices(virtio_devices));
        }
        let consoles = self.virtio_consoles.iter().map(|console| &console.endpoint);
        let endpoints = self.serial.iter().chain(consoles);
        if endpoints
            .filter(|&endpoint| *endpoint == Endpoint::Stdio)
            .count()
            > 1
        {
            return Err(SpecError::SharedStdio);
        }
        let mut ids = BTreeSet::new();
        for disk in &self.disks {
            if !ids.insert(&disk.id) {
                return Err(SpecError::DuplicateDisk(disk.id.clone()));
            }
        }
        let mut ids = BTreeSet::new();
        for console in &self.virtio_consoles {
            if !ids.insert(&console.id) {
                return Err(SpecError::DuplicateVirtioConsole(console.id.clone()));
            }
        }
        Ok(())
    }

    /// Returns the same devices with paths that do not depend on the working directory, for a process
    /// that may have another one.
    pub(crate) fn with_absolute_paths(mut self) -> io::Result<Self> {
        for disk in &mut self.disks {
            disk.path = path::absolute(&disk.path)?;
        }
        let consoles = self.virtio_consoles.iter_mut();
        let consoles = consoles.map(|console| &mut console.endpoint);
        for endpoint in self.serial.iter_mut().chain(consoles) {
            if let Endpoint::File(path) = endpoint {
                *path = path::absolute(&*path)?;
            }
        }
        Ok(self)
    }

    /// Returns the same devices with the host side that `config` asks for.
    pub(crate) fn with_host_side(mut self, config: &RestoreVm) -> Result<Self, SpecError> {
        let mut seen = BTreeSet::new();
        for RestoreDisk { id, path } in &config.disks {
            if !seen.insert(id) {
                return Err(SpecError::DuplicateDisk(id.clone()));
            }
            let disk = self.disks.iter_mut().find(|disk| disk.id == *id);
            let disk = disk.ok_or_else(|| SpecError::NoSuchDisk(id.clone()))?;
            disk.path.clone_from(path);
        }
        if let Some(config) = &config.serial {
            let serial = self.serial.as_mut().ok_or(SpecError::NoSerial)?;
            *serial = Endpoint::try_from(&config.endpoint)?;
        }
        let mut seen = BTreeSet::new();
        for config in &config.virtio_consoles {
            if !seen.insert(&config.id) {
                return Err(SpecError::DuplicateVirtioConsole(config.id.clone()));
            }
            let mut consoles = self.virtio_consoles.iter_mut();
            let console = consoles.find(|console| console.id == config.id);
            let console =
                console.ok_or_else(|| SpecError::NoSuchVirtioConsole(config.id.clone()))?;
            *console = VirtioConsole::try_from(config)?;
        }
        self.check()?;
        Ok(self)
    }

    pub(crate) fn disks(&self) -> &[Disk] {
        &self.disks
    }

    pub(crate) fn disk_placement(&self) -> Placement {
        self.disk_placement
    }

    pub(crate) fn serial(&self) -> Option<&Endpoint> {
        self.serial.as_ref()
    }

    pub(crate) fn virtio_consoles(&self) -> &[VirtioConsole] {
        &self.virtio_consoles
    }

    /// Returns how many root ports the machine has.
    pub(crate) fn root_ports(&self) -> u8 {
        match self.disk_placement {
            Placement::RootBus => 0,
            Placement::BehindPort => self.disks.len() as u8,
        }
    }
}

/// Returns the endpoint of the serial port, if there is one, and the virtio consoles, with the short
/// form of a console taken for what it stands for.
fn consoles(
    draft: &MachineSpecDraft,
) -> Result<(Option<&EndpointConfig>, Vec<VirtioConsoleConfig>), SpecError> {
    let mut serial = draft.serial.as_ref().map(|serial| &serial.endpoint);
    let mut virtio = draft.virtio_consoles.clone();
    if let Some(ConsoleConfig { device, endpoint }) = &draft.console {
        match device {
            ConsoleDevice::Serial => {
                if serial.replace(endpoint).is_some() {
                    return Err(SpecError::DuplicateSerial);
                }
            }
            ConsoleDevice::Virtio => virtio.insert(
                0,
                VirtioConsoleConfig {
                    id: SHORT_FORM_ID.to_owned(),
                    endpoint: endpoint.clone(),
                },
            ),
        }
    }
    Ok((serial, virtio))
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
    fn what_no_device_model_serves_is_unsupported() {
        let unix = MachineSpecDraft {
            serial: Some(SerialConfig {
                endpoint: EndpointConfig::Unix {
                    path: "/run/console.sock".into(),
                },
            }),
            ..bootable()
        };
        let mut initrd = bootable();
        initrd.boot.as_mut().unwrap().initrd = Some("/initrd.img".into());
        for draft in [unix, initrd] {
            assert!(matches!(spec(&draft), Err(SpecError::Unsupported(_))));
        }
    }

    #[test]
    fn a_serial_port_exists_only_if_configured_once() {
        assert_eq!(spec(&bootable()).unwrap().devices().serial(), None);

        let serial = MachineSpecDraft {
            serial: Some(SerialConfig {
                endpoint: EndpointConfig::Null {},
            }),
            ..bootable()
        };
        assert_eq!(
            spec(&serial).unwrap().devices().serial(),
            Some(&Endpoint::Null)
        );

        let console = Some(ConsoleConfig {
            device: ConsoleDevice::Serial,
            endpoint: EndpointConfig::Stdio {},
        });
        let short = MachineSpecDraft {
            console: console.clone(),
            ..bootable()
        };
        assert_eq!(
            spec(&short).unwrap().devices().serial(),
            Some(&Endpoint::Stdio)
        );

        let both = MachineSpecDraft { console, ..serial };
        assert_eq!(spec(&both), Err(SpecError::DuplicateSerial));
    }

    fn disk(id: &str) -> DiskConfig {
        DiskConfig {
            id: id.into(),
            path: "/disk".into(),
            read_only: false,
        }
    }

    #[test]
    fn disks_need_distinct_ids_and_a_place_on_the_bus() {
        let mut draft = bootable();
        draft.disks = (0..MAX_VIRTIO_DEVICES)
            .map(|index| disk(&index.to_string()))
            .collect();
        assert_eq!(
            spec(&draft).unwrap().devices().disks().len(),
            MAX_VIRTIO_DEVICES
        );

        draft.disks[1].id = "0".into();
        assert_eq!(spec(&draft), Err(SpecError::DuplicateDisk("0".into())));
        draft.disks[1].id = "1".into();
        draft
            .virtio_consoles
            .push(virtio_console("1", EndpointConfig::Null {}));
        let error = SpecError::TooManyVirtioDevices(MAX_VIRTIO_DEVICES + 1);
        assert_eq!(spec(&draft), Err(error));
        draft.disks.pop();
        assert!(spec(&draft).is_ok());
    }

    fn virtio_console(id: &str, endpoint: EndpointConfig) -> VirtioConsoleConfig {
        VirtioConsoleConfig {
            id: id.into(),
            endpoint,
        }
    }

    fn console_endpoints(draft: &MachineSpecDraft) -> Vec<Endpoint> {
        let spec = spec(draft).unwrap();
        let consoles = spec.devices().virtio_consoles().iter();
        consoles.map(|console| console.endpoint.clone()).collect()
    }

    #[test]
    fn virtio_consoles_keep_their_order_after_the_short_form() {
        let mut draft = bootable();
        draft.virtio_consoles = vec![
            virtio_console("a", EndpointConfig::Null {}),
            virtio_console("b", EndpointConfig::File { path: "/b".into() }),
        ];
        let expected = [Endpoint::Null, Endpoint::File("/b".into())];
        assert_eq!(console_endpoints(&draft), expected);

        draft.console = Some(ConsoleConfig {
            device: ConsoleDevice::Virtio,
            endpoint: EndpointConfig::Stdio {},
        });
        let expected = [Endpoint::Stdio, Endpoint::Null, Endpoint::File("/b".into())];
        assert_eq!(console_endpoints(&draft), expected);

        draft.virtio_consoles[1].id = SHORT_FORM_ID.into();
        let error = SpecError::DuplicateVirtioConsole(SHORT_FORM_ID.into());
        assert_eq!(spec(&draft), Err(error));
    }

    #[test]
    fn a_saved_device_gets_another_host_side_but_stays_the_same() {
        let mut draft = bootable();
        draft.serial = Some(SerialConfig {
            endpoint: EndpointConfig::Stdio {},
        });
        draft.disks = vec![disk("a"), disk("b")];
        draft.virtio_consoles = vec![virtio_console("c", EndpointConfig::Null {})];
        let saved = spec(&draft).unwrap().devices().clone();
        let restore = |change: &dyn Fn(&mut RestoreVm)| {
            let mut config = RestoreVm {
                dir: "/snapshot".into(),
                resume: false,
                disks: vec![],
                serial: None,
                virtio_consoles: vec![],
            };
            change(&mut config);
            config
        };
        let nothing = restore(&|_| {});
        assert_eq!(saved.clone().with_host_side(&nothing).unwrap(), saved);

        let copy = |id: &str| RestoreDisk {
            id: id.into(),
            path: "/copy".into(),
        };
        let stdio = || virtio_console("c", EndpointConfig::Stdio {});
        let null = SerialConfig {
            endpoint: EndpointConfig::Null {},
        };
        let swapped = restore(&|config| {
            config.disks = vec![copy("b")];
            config.serial = Some(null.clone());
            config.virtio_consoles = vec![stdio()];
        });
        let mut expected = saved.clone();
        expected.disks[1].path = "/copy".into();
        expected.serial = Some(Endpoint::Null);
        expected.virtio_consoles[0].endpoint = Endpoint::Stdio;
        assert_eq!(saved.clone().with_host_side(&swapped).unwrap(), expected);

        let error = |saved: &DeviceSpec, change: &dyn Fn(&mut RestoreVm)| {
            let result = saved.clone().with_host_side(&restore(change));
            result.unwrap_err()
        };
        assert_eq!(
            error(&saved, &|config| config.disks = vec![copy("c")]),
            SpecError::NoSuchDisk("c".into())
        );
        assert_eq!(
            error(&saved, &|config| config.disks = vec![copy("a"), copy("a")]),
            SpecError::DuplicateDisk("a".into())
        );
        assert_eq!(
            error(&saved, &|config| config.virtio_consoles = vec![stdio()]),
            SpecError::SharedStdio
        );
        let bare = DeviceSpec::default();
        assert_eq!(
            error(&bare, &|config| config.serial = Some(null.clone())),
            SpecError::NoSerial
        );
        assert_eq!(
            error(&bare, &|config| config.virtio_consoles = vec![stdio()]),
            SpecError::NoSuchVirtioConsole("c".into())
        );
    }

    #[test]
    fn a_saved_path_does_not_depend_on_the_working_directory() {
        let mut draft = bootable();
        let relative = |name: &str| DiskConfig {
            path: name.into(),
            ..disk(name)
        };
        draft.disks = vec![disk("a"), relative("b")];
        draft.virtio_consoles = vec![
            virtio_console("c", EndpointConfig::File { path: "c".into() }),
            virtio_console("d", EndpointConfig::Null {}),
        ];
        let devices = spec(&draft).unwrap().devices().clone();
        let here = std::env::current_dir().unwrap();
        let mut expected = devices.clone();
        expected.disks[1].path = here.join("b");
        expected.virtio_consoles[0].endpoint = Endpoint::File(here.join("c"));
        assert_eq!(devices.with_absolute_paths().unwrap(), expected);
    }

    #[test]
    fn linux_has_no_more_than_eight_virtio_consoles() {
        let mut draft = bootable();
        draft.virtio_consoles = (0..=MAX_VIRTIO_CONSOLES)
            .map(|index| virtio_console(&index.to_string(), EndpointConfig::Null {}))
            .collect();
        let error = SpecError::TooManyVirtioConsoles(MAX_VIRTIO_CONSOLES + 1);
        assert_eq!(spec(&draft), Err(error));
        draft.virtio_consoles.pop();
        assert!(spec(&draft).is_ok());
    }

    #[test]
    fn stdio_belongs_to_one_device() {
        let mut draft = bootable();
        draft.serial = Some(SerialConfig {
            endpoint: EndpointConfig::Stdio {},
        });
        assert!(spec(&draft).is_ok());
        draft
            .virtio_consoles
            .push(virtio_console("a", EndpointConfig::Stdio {}));
        assert_eq!(spec(&draft), Err(SpecError::SharedStdio));
    }
}

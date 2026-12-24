use std::path::PathBuf;

use api_macros::api_type;

use crate::VmmCommand;
use crate::logger::LoggerConfig;

#[api_type(deserialize = false, schema = false)]
#[derive(Debug, Default)]
pub struct Config {
    pub dragonball: ProcessConfig,
    pub commands: Vec<VmmCommand>,
}

#[cfg(feature = "serde")]
impl Config {
    pub fn parse(value: serde_json::Value) -> Result<Self, serde::de::value::Error> {
        use serde::de::Error as _;
        use serde::de::value::Error;
        use serde_json::Value;

        let Value::Object(mut object) = value else {
            return Err(Error::custom("expected a config object"));
        };
        let dragonball = match object.remove("dragonball") {
            Some(value) => serde_json::from_value(value).map_err(|error| {
                Error::custom(format_args!("parse process config (.dragonball): {error}"))
            })?,
            None => ProcessConfig::default(),
        };
        let commands = crate::metadata::CONFIG_BINDINGS.parse(Value::Object(object))?;
        Ok(Self {
            dragonball,
            commands,
        })
    }
}

#[cfg(feature = "schema")]
pub fn schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
    crate::metadata::CONFIG_BINDINGS.schema(generator)
}

/// Process-level config.
#[api_type]
#[derive(Debug, Clone, Default)]
#[serde(default, deny_unknown_fields)]
pub struct ProcessConfig {
    /// The ID of the dragonball instance, default to a random string.
    pub id: Option<String>,

    /// Launch an API server and specify the path to the api socket.
    pub api_sock: Option<PathBuf>,

    /// Specify the path to the KVM device.
    pub kvm_dev: Option<PathBuf>,

    /// What happens to a thread of the VMM that uses a system call it has no need for.
    pub seccomp: SeccompMode,

    /// Initial logger configuration. Omitted fields use the process defaults.
    pub logger: LoggerConfig,
}

#[api_type]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum SeccompMode {
    /// The VMM writes a crash log and ends, because the guest may have taken over the thread.
    #[default]
    Enforce,
    /// The kernel logs the system call and carries it out. For finding out what a thread needs.
    Log,
    /// Threads may use all system calls. For debugging.
    Off,
}

#[cfg(all(test, feature = "serde"))]
mod tests {
    use super::*;
    use crate::boot::{BootConfig, SetBoot};
    use crate::console::{
        AddVirtioConsole, ConsoleConfig, ConsoleDevice, EndpointConfig, SetConsole,
        VirtioConsoleConfig,
    };
    use crate::disk::{AddDisk, DiskConfig};
    use crate::machine::{SetCpus, SetMemoryMib};

    #[test]
    fn example_machine_section_becomes_commands() {
        let config = Config::parse(serde_json::json!({
            "machine": {
                "cpus": 2,
                "memory_mib": 1024,
                "console": "serial,stdio",
                "virtio_consoles": [{ "id": "main", "endpoint": { "type": "null" } }],
                "boot": { "kernel": "/path/to/pvh-vmlinux" },
                "disks": [{
                    "id": "rootfs",
                    "path": "/path/to/rootfs.ext4",
                    "read_only": true,
                }],
            },
        }))
        .unwrap();
        let commands: Vec<_> = config
            .commands
            .into_iter()
            .map(|command| format!("{command:?}"))
            .collect();
        let expected = [
            format!("{:?}", VmmCommand::SetCpus(SetCpus(2), ())),
            format!("{:?}", VmmCommand::SetMemoryMib(SetMemoryMib(1024), ())),
            format!(
                "{:?}",
                VmmCommand::SetBoot(
                    SetBoot(BootConfig {
                        kernel: "/path/to/pvh-vmlinux".into(),
                        cmdline: None,
                        initrd: None,
                    }),
                    (),
                )
            ),
            format!(
                "{:?}",
                VmmCommand::AddDisk(
                    AddDisk(DiskConfig {
                        id: "rootfs".into(),
                        path: "/path/to/rootfs.ext4".into(),
                        read_only: true,
                    }),
                    (),
                )
            ),
            format!(
                "{:?}",
                VmmCommand::AddVirtioConsole(
                    AddVirtioConsole(VirtioConsoleConfig {
                        id: "main".into(),
                        endpoint: EndpointConfig::Null {},
                    }),
                    (),
                )
            ),
            format!(
                "{:?}",
                VmmCommand::SetConsole(
                    SetConsole(ConsoleConfig {
                        device: ConsoleDevice::Serial,
                        endpoint: EndpointConfig::Stdio {},
                    }),
                    (),
                )
            ),
        ];
        assert_eq!(commands, expected);
    }

    /// See the order of the operations in [`crate::VmmOp`].
    #[test]
    fn restoring_comes_after_whatever_does_not_go_with_it() {
        let config = Config::parse(serde_json::json!({
            "restore": { "dir": "/snapshot", "resume": true },
            "machine": { "cpus": 2, "console": "serial,stdio" },
        }))
        .unwrap();
        assert_eq!(config.commands.len(), 3);
        let last = config.commands.last();
        assert!(matches!(last, Some(VmmCommand::RestoreVm(..))));
    }
}

use std::path::PathBuf;

use api_macros::api_type;

/// Gives the machine a serial port, which is `ttyS0` in the guest.
#[api_type]
#[derive(Debug, Clone, PartialEq, Eq)]
#[serde(transparent)]
pub struct SetSerial(pub SerialConfig);

/// The legacy serial port. It exits to the VMM for every byte, so prefer a virtio console for
/// anything but early boot messages.
#[api_type]
#[derive(Debug, Clone, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SerialConfig {
    /// The host side of the serial port.
    pub endpoint: EndpointConfig,
}

/// Adds a virtio console. The first one is `hvc0` in the guest, the next one `hvc1`.
#[api_type]
#[derive(Debug, Clone, PartialEq, Eq)]
#[serde(transparent)]
pub struct AddVirtioConsole(pub VirtioConsoleConfig);

/// A virtio-console device with one port.
#[api_type]
#[derive(Debug, Clone, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct VirtioConsoleConfig {
    /// Unique console identifier.
    pub id: String,
    /// The host side of the console.
    pub endpoint: EndpointConfig,
}

/// Where the output of a guest character device goes, and where its input comes from.
#[api_type]
#[derive(Debug, Clone, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum EndpointConfig {
    /// The stdin and stdout of the VMM, which only one device can use.
    Stdio {},
    /// Discards output and has no input.
    Null {},
    /// Appends output to a file, which is created if it does not exist. Has no input.
    File { path: PathBuf },
    /// The VMM listens on this Unix socket and serves one client at a time.
    Unix { path: PathBuf },
}

/// Adds one console in short form, instead of by [`SetSerial`] or [`AddVirtioConsole`].
#[api_type]
#[derive(Debug, Clone, PartialEq, Eq)]
#[serde(transparent)]
pub struct SetConsole(pub ConsoleConfig);

/// Short form of one console: `<device>,<endpoint>`, for example `serial,stdio` or
/// `virtio,file=/run/vm/console.log`. The device is `serial` or `virtio`, and the endpoint is
/// `stdio`, `null`, `file=<path>` or `unix=<path>`.
///
/// It stands for the `serial` section, or for the first of the `virtio_consoles`, with the ID
/// `console`. The kernel command line is not adapted to it.
#[api_type(serialize = false)]
#[derive(Debug, Clone, PartialEq, Eq)]
#[serde(try_from = "String")]
#[schemars(
    with = "String",
    extend("pattern" = r"^(serial|virtio),(stdio|null|(file|unix)=[\s\S]+)$")
)]
pub struct ConsoleConfig {
    pub device: ConsoleDevice,
    pub endpoint: EndpointConfig,
}

/// Kind of device a [`ConsoleConfig`] stands for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConsoleDevice {
    Serial,
    Virtio,
}

impl TryFrom<String> for ConsoleConfig {
    type Error = &'static str;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        let (device, endpoint) = value
            .split_once(',')
            .ok_or("expected `<device>,<endpoint>`, for example `serial,stdio`")?;
        let device = match device {
            "serial" => ConsoleDevice::Serial,
            "virtio" => ConsoleDevice::Virtio,
            _ => return Err("expected `serial` or `virtio` before the comma"),
        };
        let endpoint = match endpoint.split_once('=') {
            None if endpoint == "stdio" => EndpointConfig::Stdio {},
            None if endpoint == "null" => EndpointConfig::Null {},
            Some(("file", path)) if !path.is_empty() => EndpointConfig::File { path: path.into() },
            Some(("unix", path)) if !path.is_empty() => EndpointConfig::Unix { path: path.into() },
            _ => {
                return Err(
                    "expected `stdio`, `null`, `file=<path>` or `unix=<path>` after the comma",
                );
            }
        };
        Ok(Self { device, endpoint })
    }
}

#[cfg(feature = "serde")]
impl serde::Serialize for ConsoleConfig {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let device = match self.device {
            ConsoleDevice::Serial => "serial",
            ConsoleDevice::Virtio => "virtio",
        };
        let (kind, path) = match &self.endpoint {
            EndpointConfig::Stdio {} => {
                return serializer.collect_str(&format_args!("{device},stdio"));
            }
            EndpointConfig::Null {} => {
                return serializer.collect_str(&format_args!("{device},null"));
            }
            EndpointConfig::File { path } => ("file", path),
            EndpointConfig::Unix { path } => ("unix", path),
        };
        let path = path
            .to_str()
            .filter(|path| !path.is_empty())
            .ok_or_else(|| serde::ser::Error::custom("console path must be nonempty UTF-8"))?;
        serializer.collect_str(&format_args!("{device},{kind}={path}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_form_names_a_device_and_an_endpoint() {
        let parse = |value: &str| ConsoleConfig::try_from(value.to_owned());
        let path = PathBuf::from("/a,b=c");
        for (value, device, endpoint) in [
            (
                "serial,stdio",
                ConsoleDevice::Serial,
                EndpointConfig::Stdio {},
            ),
            (
                "virtio,null",
                ConsoleDevice::Virtio,
                EndpointConfig::Null {},
            ),
            (
                "virtio,file=/a,b=c",
                ConsoleDevice::Virtio,
                EndpointConfig::File { path: path.clone() },
            ),
            (
                "serial,unix=/a,b=c",
                ConsoleDevice::Serial,
                EndpointConfig::Unix { path },
            ),
        ] {
            let config = ConsoleConfig { device, endpoint };
            assert_eq!(parse(value), Ok(config.clone()));
            #[cfg(feature = "serde")]
            {
                assert_eq!(serde_json::to_value(&config).unwrap(), value);
                let operation: SetConsole = serde_json::from_value(value.into()).unwrap();
                assert_eq!(operation.0, config);
            }
        }
        for value in [
            "",
            "stdio",
            "serial",
            "serial,",
            "tty,stdio",
            "Serial,stdio",
            "serial, stdio",
            "virtio,file",
            "virtio,file=",
            "virtio,stdio=",
            "virtio,pipe=/a",
        ] {
            assert!(parse(value).is_err(), "{value:?}");
        }
    }

    #[cfg(feature = "serde")]
    #[test]
    fn endpoints_are_tables_tagged_by_type() {
        use serde_json::json;

        let parse = |endpoint| {
            serde_json::from_value::<SetSerial>(json!({ "endpoint": endpoint }))
                .map(|serial| serial.0.endpoint)
        };
        for (value, endpoint) in [
            (json!({ "type": "stdio" }), EndpointConfig::Stdio {}),
            (json!({ "type": "null" }), EndpointConfig::Null {}),
            (
                json!({ "type": "file", "path": "/a" }),
                EndpointConfig::File { path: "/a".into() },
            ),
            (
                json!({ "type": "unix", "path": "/a" }),
                EndpointConfig::Unix { path: "/a".into() },
            ),
        ] {
            assert_eq!(serde_json::to_value(&endpoint).unwrap(), value);
            assert_eq!(parse(value).unwrap(), endpoint);
        }
        for value in [
            json!("stdio"),
            json!({ "type": "file" }),
            json!({ "type": "pipe" }),
            json!({ "type": "stdio", "path": "/a" }),
            json!({ "type": "file", "path": "/a", "mode": 1 }),
        ] {
            assert!(parse(value.clone()).is_err(), "{value}");
        }
        assert!(serde_json::from_value::<SetSerial>(json!({})).is_err());
        let endpoint = json!({ "type": "null" });
        assert!(
            serde_json::from_value::<AddVirtioConsole>(json!({ "endpoint": endpoint })).is_err()
        );
    }
}

use std::path::PathBuf;

use api_macros::api_type;

use crate::console::{SerialConfig, VirtioConsoleConfig};

/// Saves the paused VM into a directory, from which `RestoreVm` makes it go on.
///
/// Answered once the snapshot is complete and on stable storage. The VM is still paused then, or
/// again if saving failed.
///
/// Disks are not part of the snapshot. If the VM is to go on, copy them before resuming it: the
/// snapshot fits only what is on them now.
#[api_type]
#[derive(Debug, Clone, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SaveSnapshot {
    /// The directory to save to, which is created if it does not exist. It must not hold a snapshot
    /// already.
    pub dir: PathBuf,
}

/// Makes a VM go on from a snapshot that `SaveSnapshot` wrote. The guest does not notice, except
/// that its time of day is behind.
///
/// Accepted only by a VMM that has not been configured in any other way. Answered once the VM is
/// paused, or runs if asked to. If it cannot be restored, the VMM is as before.
///
/// The host must offer guests the same CPU features as the one the snapshot was made on, and the
/// disks must be as they were then. The snapshot is left as it is, and can be used again.
#[api_type]
#[derive(Debug, Clone, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct RestoreVm {
    /// The directory with the snapshot.
    pub dir: PathBuf,
    /// Let the VM run instead of leaving it paused.
    #[serde(default)]
    pub resume: bool,
    /// Disks to take from elsewhere. The others are taken from where they were.
    #[serde(default)]
    pub disks: Vec<RestoreDisk>,
    /// Another host side of the serial port.
    #[serde(default)]
    pub serial: Option<SerialConfig>,
    /// Another host side of some virtio consoles, by their identifiers.
    #[serde(default)]
    pub virtio_consoles: Vec<VirtioConsoleConfig>,
}

/// A file to use for a disk of a saved VM, in place of the one it had.
#[api_type]
#[derive(Debug, Clone, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct RestoreDisk {
    /// The identifier that the disk was added with.
    pub id: String,
    /// Path to a copy of what was on the disk when the VM was saved.
    pub path: PathBuf,
}

#[cfg(all(test, feature = "serde"))]
mod tests {
    use super::*;

    #[test]
    fn only_the_directory_is_required() {
        let restore: RestoreVm =
            serde_json::from_value(serde_json::json!({ "dir": "/snapshot" })).unwrap();
        let expected = RestoreVm {
            dir: "/snapshot".into(),
            resume: false,
            disks: vec![],
            serial: None,
            virtio_consoles: vec![],
        };
        assert_eq!(restore, expected);
        for invalid in [
            serde_json::json!({ "resume": true }),
            serde_json::json!({ "dir": "/snapshot", "cpus": 2 }),
            // A copy cannot be made read-only: the guest knows what the disk was.
            serde_json::json!({
                "dir": "/snapshot",
                "disks": [{ "id": "root", "path": "/copy", "read_only": true }],
            }),
        ] {
            assert!(serde_json::from_value::<RestoreVm>(invalid).is_err());
        }
    }
}

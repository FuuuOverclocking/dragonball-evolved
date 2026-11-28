use std::path::PathBuf;

/// Builds the VM from the current configuration without running any vCPU.
#[api_macros::api_type]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Build;

/// Builds the VM from the current configuration (if not yet), then boots it.
#[api_macros::api_type]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Start;

#[api_macros::api_type]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ShutdownVmm;

/// Parks every vCPU and freezes device activity before replying.
#[api_macros::api_type]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Pause;

/// Continues a paused guest, including one restored from a snapshot.
#[api_macros::api_type]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Resume;

/// Destination for save, or existing snapshot directory for restore.
#[api_macros::api_type]
#[derive(Debug, Clone, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SnapshotConfig {
    pub path: PathBuf,
}

/// Publishes a new local snapshot directory. Only admitted while paused.
#[api_macros::api_type]
#[derive(Debug, Clone, PartialEq, Eq)]
#[serde(transparent)]
pub struct SaveSnapshot(pub SnapshotConfig);

/// Replays a local snapshot into a paused VM, without loading a kernel.
#[api_macros::api_type]
#[derive(Debug, Clone, PartialEq, Eq)]
#[serde(transparent)]
pub struct RestoreSnapshot(pub SnapshotConfig);

#[cfg(all(test, feature = "serde"))]
mod tests {
    use super::*;

    #[test]
    fn snapshot_operations_share_a_strict_path_shape() {
        let value = serde_json::json!({"path": "/snapshots/one"});
        let save: SaveSnapshot = serde_json::from_value(value.clone()).unwrap();
        let restore: RestoreSnapshot = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(save.0, restore.0);
        assert_eq!(serde_json::to_value(save).unwrap(), value);
        assert!(
            serde_json::from_value::<RestoreSnapshot>(
                serde_json::json!({"path": "/s", "kernel": "/vmlinux"})
            )
            .is_err()
        );
    }
}

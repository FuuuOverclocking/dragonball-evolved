use std::num::NonZeroU64;
use std::path::PathBuf;

/// Process-local lifecycle policy, never part of the VM specification or snapshot.
#[api_macros::api_type]
#[derive(Debug, Clone, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct LifecyclePolicy {
    pub error_hold: bool,
    #[schemars(extend("minimum" = 1))]
    pub pause_timeout_ms: NonZeroU64,
    #[schemars(extend("minimum" = 1))]
    pub stopping_timeout_ms: Option<NonZeroU64>,
}

impl Default for LifecyclePolicy {
    fn default() -> Self {
        Self {
            error_hold: false,
            pause_timeout_ms: NonZeroU64::new(10_000).unwrap(),
            stopping_timeout_ms: None,
        }
    }
}

/// Updates policy only while the VMM is configuring.
#[api_macros::api_type]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[serde(transparent)]
pub struct SetLifecyclePolicy(pub LifecyclePolicy);

/// Builds the VM into Owned/Paused, ready for Resume or a snapshot.
#[api_macros::api_type]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Build;

/// Configuring-only shortcut that builds and runs the VM; use Resume after Build.
#[api_macros::api_type]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Start;

/// Injects an ACPI power-button event into an Owned/Running guest and replies immediately.
#[api_macros::api_type]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PressPowerButton;

/// Stops an owned VM, draining and flushing its backends before process exit.
#[api_macros::api_type]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PowerOffVm;

/// Shuts down the VMM in any phase, including releasing an ErrorHeld scene.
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

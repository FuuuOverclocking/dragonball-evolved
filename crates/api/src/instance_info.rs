#[api_macros::api_type]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GetInstanceInfo;

#[api_macros::api_type]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InstanceInfo {
    pub id: String,
    pub version: String,
    pub state: VmmState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diagnostic: Option<DiagnosticScene>,
}

#[api_macros::api_type]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiagnosticScene {
    pub freeze_confirmed: bool,
    pub residual_task: bool,
    pub resources_reclaimed: bool,
}

/// Process ownership and lifecycle; a guest state exists only while owned.
#[api_macros::api_type]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[serde(tag = "phase", rename_all = "snake_case")]
pub enum VmmState {
    #[default]
    Configuring,
    Importing,
    Owned {
        guest: GuestState,
    },
    Stopping,
    ErrorHeld,
}

#[api_macros::api_type]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[serde(tag = "phase", rename_all = "snake_case")]
pub enum GuestState {
    Running,
    /// vCPUs and device activity are quiesced, including immediately after Build.
    Paused,
    Busy {
        operation: BusyOperation,
    },
}

/// Owned-only transitions; irreversible teardown is VmmState::Stopping instead.
#[api_macros::api_type]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum BusyOperation {
    Pausing,
    Snapshotting,
    Freezing,
}

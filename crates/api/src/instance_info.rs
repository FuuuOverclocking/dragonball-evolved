#[api_macros::api_type]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GetInstanceInfo;

#[api_macros::api_type]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InstanceInfo {
    pub id: String,
    pub version: String,
    pub state: VmState,
}

#[api_macros::api_type]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum VmState {
    /// No VM yet; configuration operations are accepted.
    #[default]
    Configuring,

    /// Reading a snapshot, or receiving live-upgrade state; the VM does not run yet.
    Importing,

    /// The guest is running.
    Running,

    /// Waiting for every vCPU and device worker to quiesce.
    Pausing,

    /// The VM is built and its vCPUs do not run: either never started or quiesced.
    Paused,

    /// Writing a snapshot of the paused VM, which is paused again after that.
    Saving,

    /// Resetting the machine in place. Reserved; no VMM enters it yet.
    Resetting,

    /// Tearing the VM down; the VMM process exits once teardown converges.
    Stopping,

    /// Holding the VM after an unrecoverable fault for inspection until `ShutdownVmm`.
    ErrorHeld,
}

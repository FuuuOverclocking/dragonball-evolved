/// Builds the VM from the current configuration without running any vCPU.
#[api_macros::api_type]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BuildVm;

/// Builds the VM from the current configuration (if not yet), then boots it.
#[api_macros::api_type]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StartVm;

/// Cuts the VM's power: stops every vCPU and device, then the VMM process exits.
///
/// Accepted only while the VMM owns a running or paused VM.
#[api_macros::api_type]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PowerOffVm;

/// Shuts down the VMM process from any state; `SIGINT`, `SIGTERM` and `SIGHUP` do the same.
#[api_macros::api_type]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ShutdownVmm;

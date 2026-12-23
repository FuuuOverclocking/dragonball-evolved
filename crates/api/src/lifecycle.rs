/// Builds the VM from the current configuration and leaves it paused, before its first instruction.
/// `ResumeVm` lets it boot.
///
/// Answered once the VM is paused. If the VM cannot be built, the request fails and the
/// configuration stays editable. If not every vCPU can be started, it fails with `internal` and the
/// VMM shuts down.
#[api_macros::api_type]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BuildVm;

/// Builds the VM from the current configuration and lets it boot: `BuildVm` and `ResumeVm` in one.
///
/// Answered once the VM runs. Fails like `BuildVm`. A VM that has been built is paused like any
/// other, so only `ResumeVm` applies to it.
#[api_macros::api_type]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StartVm;

/// Pauses the VM: every vCPU completes its current instruction and leaves the guest.
///
/// Answered once the VM is paused, at once if it already is. After a minute the request fails with
/// `timed_out`, but the VM keeps pausing. `ResumeVm` calls that off, and then the request fails with
/// `aborted`.
#[api_macros::api_type]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PauseVm;

/// Lets a paused VM run again, or calls off a pause in progress.
#[api_macros::api_type]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResumeVm;

/// Presses the power button of the VM, which asks its guest to shut down. The VMM exits once the
/// guest has powered off.
///
/// Accepted only while the VM is running. Answered once the button is pressed: whether and when the
/// guest acts on it is up to the guest, and one that is still booting may miss it. `PowerOffVm`
/// does not ask.
#[api_macros::api_type]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PressPowerButton;

/// Cuts the VM's power: stops every vCPU and device, then the VMM process exits.
///
/// Accepted only while the VMM owns a running or paused VM; `busy` while it is pausing.
///
/// Answered once the VM is stopping, which cannot be undone. Wait for the process to exit to know
/// that it has stopped; the exit code tells whether there was a fault.
#[api_macros::api_type]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PowerOffVm;

/// Shuts down the VMM process from any state; `SIGINT`, `SIGTERM` and `SIGHUP` do the same.
///
/// Answered once the shutdown has begun, which cannot be undone. Wait for the process to exit to
/// know that it is complete; the exit code tells whether there was a fault.
#[api_macros::api_type]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ShutdownVmm;

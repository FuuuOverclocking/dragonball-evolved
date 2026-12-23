//! Assembly of a machine that goes on from a snapshot.

use std::io;

use api::{ApiError, ApiErrorKind};

use crate::devices::RestoreDevicesError;
use crate::kvm::{KvmContext, KvmError, PausedCycles, StateError};
use crate::machine::build::{self, BuildError, Consoles, Machine};
use crate::snapshot::{CpuidTable, DiskStamp, Loaded};

/// Why a machine cannot go on from a snapshot.
#[derive(Debug, thiserror::Error)]
pub(crate) enum RestoreError {
    #[error(transparent)]
    Build(#[from] BuildError),
    #[error("this host offers guests another CPU than the one before: CPUID leaf {0:#x} differs")]
    OtherCpu(u32),
    #[error("look at disk {id:?}: {source}")]
    LookAtDisk { id: String, source: io::Error },
    #[error("disk {id:?} is not as the VM left it: expected {expected:?}, found {actual:?}")]
    OtherDisk {
        id: String,
        expected: DiskStamp,
        actual: DiskStamp,
    },
    #[error("vCPU {index}: {source}")]
    Vcpu { index: usize, source: StateError },
    #[error("restore the interrupt controllers: {0}")]
    Irqchips(#[source] KvmError),
    #[error(transparent)]
    Devices(#[from] RestoreDevicesError),
}

impl From<KvmError> for RestoreError {
    fn from(error: KvmError) -> Self {
        Self::Build(error.into())
    }
}

impl From<RestoreError> for ApiError {
    fn from(error: RestoreError) -> Self {
        let kind = match &error {
            RestoreError::Build(error) => error.api_kind(),
            RestoreError::OtherCpu(_) => ApiErrorKind::Unsupported,
            RestoreError::OtherDisk { .. } | RestoreError::Devices(_) => {
                ApiErrorKind::InvalidArgument
            }
            RestoreError::LookAtDisk { .. }
            | RestoreError::Vcpu { .. }
            | RestoreError::Irqchips(_) => ApiErrorKind::Internal,
        };
        Self::new(kind, format_args!("restore the VM: {error}"))
    }
}

/// Assembles the machine that was saved, with its clocks stopped. Its character devices are those
/// in `consoles`.
pub(crate) fn restore_machine(
    ctx: &KvmContext,
    loaded: Loaded,
    consoles: Consoles,
) -> Result<Machine, RestoreError> {
    let Loaded {
        machine: saved,
        host_mem,
        disks: stamps,
    } = loaded;
    let total = u8::try_from(saved.vcpus.len()).expect("checked when it was loaded");
    let cpuid = CpuidTable::of_host(ctx, u32::from(total));
    if let Some(leaf) = cpuid.first_difference(&saved.cpuid) {
        return Err(RestoreError::OtherCpu(leaf));
    }
    let disks = build::open_disks(&saved.spec)?;
    for ((disk, spec), &expected) in disks.iter().zip(saved.spec.disks()).zip(&stamps) {
        let actual = DiskStamp::of(disk.file()).map_err(|source| RestoreError::LookAtDisk {
            id: spec.id.clone(),
            source,
        })?;
        if !expected.allows(&actual) {
            return Err(RestoreError::OtherDisk {
                id: spec.id.clone(),
                expected,
                actual,
            });
        }
    }

    // SAFETY: `host_mem` outlives `vm`, both on early return, as it was declared before, and inside
    // `Machine`, and no RAM region is unmapped at runtime.
    let vm = unsafe { build::create_vm(ctx, &saved.memory, &host_mem) }?;
    let frozen_clock = saved.vm.frozen_clock();
    let frozen_tsc = frozen_clock.tsc(PausedCycles::default());
    let mut vcpus = Vec::with_capacity(usize::from(total));
    for index in 0..total {
        vcpus.push(build::create_vcpu(ctx, &vm, index, total)?);
    }
    // Only once there are all of them, because the state of one may have it interrupt another.
    for (index, (vcpu, state)) in vcpus.iter_mut().zip(&saved.vcpus).enumerate() {
        vcpu.restore(state, frozen_tsc)
            .map_err(|source| RestoreError::Vcpu { index, source })?;
    }
    vm.restore_irqchips(&saved.vm)
        .map_err(RestoreError::Irqchips)?;
    let (mut devices, workers) =
        build::create_devices(&vm, &saved.spec, disks, consoles, &saved.memory, &host_mem)?;
    devices.restore(&vm, saved.devices)?;
    Ok(Machine {
        vcpus,
        workers,
        devices,
        vm,
        host_mem,
        memory: saved.memory,
        spec: saved.spec,
        frozen_clock: Some(frozen_clock),
    })
}

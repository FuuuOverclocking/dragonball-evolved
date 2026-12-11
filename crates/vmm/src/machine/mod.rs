//! Single-threaded `Machine` assembly and concrete slow-path PIO/MMIO dispatch.
//!
//! `Machine` is owned exclusively by `vmm-main` (zero `Arc<Mutex<dyn ...>>`). `HostMemory` is
//! kept outside `Machine` in `OwnedHostMemory` so teardown enforces dropping `KvmVm` before
//! unmapping host virtual addresses under the `AllExited` proof.

use std::collections::BTreeMap;

use logger::{info_unlimited, trace, warn};
use memory::{HostMemory, MemoryMap};
use primitive::VcpuId;
use tokio::sync::mpsc as tokio_mpsc;

use crate::arch::x86_64::boot::{
    BootError, build_memory_plan, load_pvh_kernel, realize_and_register_memslots,
};
use crate::arch::x86_64::legacy::LegacyDevices;
use crate::arch::x86_64::regs::configure_pvh_vcpu;
use crate::chardev::{ChardevEndpoint, ChardevError, ChardevRx, RawTerminalGuard, StdioClaim};
use crate::decision::exit_facts::GuestExitEvent;
use crate::decision::spec::{RebootPolicy, ValidatedVmSpec};
use crate::kvm::{FrozenKvmState, FrozenVmState, KickSignal, KvmContext, KvmError, KvmVm};
#[cfg(test)]
use crate::vcpu::VcpuTestHold;
use crate::vcpu::{SlowExitKind, VcpuHandle, VcpuMsg, VcpuSpawnError};

/// Outcome of handling one vCPU slow exit against `&mut Machine`.
pub(crate) struct SlowExitAction {
    pub(crate) reply_bytes: [u8; 8],
    pub(crate) guest_exit: Option<GuestExitEvent>,
}

/// Errors returned while assembling a VM from a [`ValidatedVmSpec`].
///
/// Assembly is atomic with respect to `Vmm::Configuring`: any failure rolls back local owners and
/// returns `StdioClaim` cleanly so the caller remains in `Configuring`.
#[derive(Debug, thiserror::Error)]
pub(crate) enum BuildError {
    #[error("KVM setup failed: {0}")]
    Kvm(#[from] KvmError),
    #[error("boot setup failed: {0}")]
    Boot(#[from] BootError),
    #[error("console endpoint setup failed: {0}")]
    Chardev(#[from] ChardevError),
    #[error("vCPU startup failed: {0}")]
    VcpuSpawn(#[from] VcpuSpawnError),
}

/// All resources produced by [`assemble_cold`], ready to enter `Vmm::Owned { guest: Paused }`.
pub(crate) struct AssembledVm {
    pub(crate) machine: Machine,
    pub(crate) host_memory: HostMemory,
    pub(crate) vcpus: BTreeMap<VcpuId, VcpuHandle>,
    pub(crate) vcpu_msg_rx: tokio_mpsc::Receiver<VcpuMsg>,
    pub(crate) initial_frozen: FrozenKvmState,
    pub(crate) terminal_guard: Option<RawTerminalGuard>,
}

/// Exclusive control-plane machine state owned by single-threaded `vmm-main`.
pub(crate) struct Machine {
    pub(crate) vm: KvmVm,
    #[allow(
        dead_code,
        reason = "retained for runtime projection and future snapshot export"
    )]
    pub(crate) memory_map: MemoryMap,
    pub(crate) legacy: LegacyDevices,
    pub(crate) chardev: ChardevEndpoint,
    pub(crate) reboot_policy: RebootPolicy,
}

impl Machine {
    /// Dispatches a vCPU slow exit synchronously on `vmm-main`.
    pub(crate) fn handle_slow_exit(&mut self, kind: SlowExitKind) -> SlowExitAction {
        let mut reply_bytes = [0u8; 8];
        let effect = match kind {
            SlowExitKind::IoIn { port, len } => {
                let n = usize::from(len);
                self.legacy.pio_read(port, &mut reply_bytes[..n])
            }
            SlowExitKind::IoOut { port, data, len } => {
                let n = usize::from(len);
                self.legacy.pio_write(port, &data[..n])
            }
            SlowExitKind::MmioRead { addr, len } => {
                let n = usize::from(len);
                trace!("unhandled MMIO read addr={addr:?} len={n}");
                reply_bytes[..n].fill(0xff);
                Default::default()
            }
            SlowExitKind::MmioWrite { addr, data, len } => {
                let n = usize::from(len);
                trace!(
                    "unhandled MMIO write addr={addr:?} len={n} data={:02x?}",
                    &data[..n]
                );
                Default::default()
            }
        };

        self.apply_legacy_effect(effect, reply_bytes)
    }

    /// Returns whether `ttyS0`'s RX staging queue has room for more host input bytes.
    pub(crate) fn can_accept_chardev_rx(&self) -> bool {
        self.legacy.can_accept_serial_rx()
    }

    /// Feeds host character-device input bytes into `ttyS0` RX FIFO (staging overflow without
    /// dropping bytes when the 64-byte hardware FIFO is full).
    pub(crate) fn handle_chardev_rx(&mut self, rx: ChardevRx) {
        if let ChardevRx::Bytes(bytes) = rx {
            let effect = self.legacy.enqueue_serial_rx(&bytes);
            let _ = self.apply_legacy_effect(effect, [0u8; 8]);
        }
    }

    fn apply_legacy_effect(
        &mut self,
        effect: crate::arch::x86_64::legacy::LegacyEffect,
        reply_bytes: [u8; 8],
    ) -> SlowExitAction {
        if !effect.tx_bytes.is_empty() {
            self.chardev.write_tx(&effect.tx_bytes);
        }
        if let Some(gsi) = effect.pulse_irq
            && let Err(err) = self.vm.pulse_irq(gsi)
        {
            warn!("failed to pulse IRQ {gsi:?}: {err}");
        }
        let guest_exit = if effect.guest_reboot {
            match self.reboot_policy {
                RebootPolicy::Exit => Some(GuestExitEvent::Reboot),
            }
        } else {
            None
        };
        SlowExitAction {
            reply_bytes,
            guest_exit,
        }
    }
}

/// Assembles a cold VM following `docs/kvm-boot-ordering.md` Phases 1-6 and leaves every vCPU
/// thread parked with an initial [`FrozenKvmState`].
pub(crate) fn assemble_cold(
    kvm_ctx: &KvmContext,
    kick_signal: KickSignal,
    spec: &ValidatedVmSpec,
    stdio_claim: &mut Option<StdioClaim>,
    #[cfg(test)] test_chardev: &mut Option<ChardevEndpoint>,
    #[cfg(test)] test_vcpu0_hold: &mut Option<VcpuTestHold>,
) -> Result<AssembledVm, BuildError> {
    // Phase 1: Create KVM VM (`NoIrqchip`) and disable SLOT_ZAP_ALL quirk.
    let vm_no_irq = KvmVm::create(kvm_ctx)?;
    let _ = vm_no_irq.disable_slot_zap_all();

    // Phase 2: Plan and realize guest RAM, then register all initial memslots before irqchip.
    let mem_plan = build_memory_plan(spec.memory_bytes)?;
    let host_memory = realize_and_register_memslots(&vm_no_irq, &mem_plan)?;

    // Phase 3: Create in-kernel IRQCHIP and PIT2 (`NoIrqchip -> IrqchipReady`).
    let vm = vm_no_irq.create_irqchip()?;

    // Phase 4: Perform non-KVM heavy boot work (loading kernel/initrd/MP table) to hide the
    // background SRCU grace period started by `create_irqchip`.
    let entry_gpa = load_pvh_kernel(&host_memory, &mem_plan, spec)?;

    // Phase 5-6: Create and configure all vCPUs.
    let supported_cpuid = kvm_ctx.supported_cpuid()?;
    let mut raw_vcpus = Vec::with_capacity(usize::from(spec.cpus));
    for cpu_idx in 0..spec.cpus {
        let vcpu = vm.create_vcpu(VcpuId::new(u32::from(cpu_idx)))?;
        configure_pvh_vcpu(&vcpu, supported_cpuid.clone(), spec.cpus, entry_gpa)?;
        raw_vcpus.push(vcpu);
    }

    // Bind host character endpoint only after KVM and kernel loading succeed so build failures
    // never leave stray terminal changes or bound Unix sockets.
    let (chardev, terminal_guard) = {
        #[cfg(test)]
        if let Some(ep) = test_chardev.take() {
            (ep, None)
        } else {
            ChardevEndpoint::create(&spec.serial, stdio_claim)?
        }
        #[cfg(not(test))]
        {
            ChardevEndpoint::create(&spec.serial, stdio_claim)?
        }
    };

    // Capture initial VM-level frozen state (quiescing PIT) before spawning parked vCPU threads.
    let frozen_vm = match FrozenVmState::capture_and_quiesce_pit(&vm) {
        Ok(state) => state,
        Err(err) => {
            reclaim_chardev_on_error(chardev, terminal_guard, stdio_claim);
            return Err(err.into());
        }
    };

    let channel_cap = usize::from(spec.cpus).saturating_mul(4).max(8);
    let (vcpu_msg_tx, vcpu_msg_rx) = tokio_mpsc::channel(channel_cap);

    let mut vcpus = BTreeMap::new();
    let mut frozen_vcpus = BTreeMap::new();
    for raw_vcpu in raw_vcpus {
        let id = raw_vcpu.id();
        #[cfg(test)]
        let hold = if id == VcpuId::new(0) {
            test_vcpu0_hold.take()
        } else {
            None
        };
        match VcpuHandle::spawn(
            raw_vcpu,
            kick_signal,
            vcpu_msg_tx.clone(),
            #[cfg(test)]
            hold,
        ) {
            Ok((handle, frozen)) => {
                vcpus.insert(id, handle);
                frozen_vcpus.insert(id, frozen);
            }
            Err(err) => {
                for (_, handle) in vcpus {
                    handle.stop_parked_for_rollback();
                }
                reclaim_chardev_on_error(chardev, terminal_guard, stdio_claim);
                return Err(err.into());
            }
        }
    }

    let machine = Machine {
        vm,
        memory_map: mem_plan.map,
        legacy: LegacyDevices::new(),
        chardev,
        reboot_policy: spec.reboot_policy,
    };

    info_unlimited!(
        "Assembled VM: vcpus={}, memory={} MiB, console={}",
        spec.cpus,
        spec.memory_bytes >> 20,
        spec.serial
    );

    Ok(AssembledVm {
        machine,
        host_memory,
        vcpus,
        vcpu_msg_rx,
        initial_frozen: FrozenKvmState {
            vm: frozen_vm,
            vcpus: frozen_vcpus,
        },
        terminal_guard,
    })
}

fn reclaim_chardev_on_error(
    chardev: ChardevEndpoint,
    terminal_guard: Option<RawTerminalGuard>,
    stdio_claim: &mut Option<StdioClaim>,
) {
    if let Some(claim) = chardev.into_reclaimed_stdio_claim() {
        *stdio_claim = Some(claim);
    }
    drop(terminal_guard);
}

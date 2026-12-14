//! Kernel ABI probes locking x86 clock, TSC offset, LAPIC timer, PIT2, and wall-clock MSR facts
//! against real `/dev/kvm`.

use std::ptr::copy_nonoverlapping;
use std::time::{Duration, Instant};
use std::{slice, thread};

use kvm_bindings::{
    KVM_CLOCK_HOST_TSC, KVM_CLOCK_REALTIME, KVM_CLOCK_TSC_STABLE, KVM_IRQCHIP_PIC_MASTER,
    KVM_MAX_CPUID_ENTRIES, KVM_PIT_SPEAKER_DUMMY, KVM_VCPU_TSC_CTRL, KVM_VCPU_TSC_OFFSET, KVMIO,
    Msrs, kvm_clock_data, kvm_device_attr, kvm_irqchip, kvm_lapic_state, kvm_msr_entry,
    kvm_pit_config, kvm_pit_state2, kvm_userspace_memory_region,
};
use kvm_ioctls::{Kvm, VcpuExit, VcpuFd, VmFd};
use rustix::mm::{MapFlags, ProtFlags, mmap_anonymous, munmap};
use vmm_sys_util::ioctl::ioctl_with_ref;
use vmm_sys_util::ioctl_iow_nr;

use crate::arch::x86_64::layout::{KVM_IDENTITY_MAP_START, KVM_TSS_START};

const MSR_IA32_TSC: u32 = 0x10;
const MSR_IA32_TSC_DEADLINE: u32 = 0x6e0;
const MSR_KVM_WALL_CLOCK_NEW: u32 = 0x4b56_4d00;
const MSR_KVM_SYSTEM_TIME_NEW: u32 = 0x4b56_4d01;

const APIC_SPIV_OFFSET: usize = 0x0f0;
const APIC_IRR_OFFSET: usize = 0x200;
const APIC_LVTT_OFFSET: usize = 0x320;
const APIC_TMICT_OFFSET: usize = 0x380;
const APIC_TMCCT_OFFSET: usize = 0x390;
const APIC_TDCR_OFFSET: usize = 0x3e0;

const APIC_SPIV_SW_ENABLE: u32 = 0x100;
const APIC_LVT_TIMER_ONESHOT: u32 = 0;
const APIC_LVT_TIMER_PERIODIC: u32 = 1 << 17;
const APIC_LVT_TIMER_TSCDEADLINE: u32 = 2 << 17;
const APIC_TDCR_DIV_1: u32 = 0x0b;

const CPUID_FEAT_ECX_TSC_DEADLINE: u32 = 1 << 24;

ioctl_iow_nr!(KVM_SET_DEVICE_ATTR, KVMIO, 0xe1, kvm_device_attr);
ioctl_iow_nr!(KVM_GET_DEVICE_ATTR, KVMIO, 0xe2, kvm_device_attr);
ioctl_iow_nr!(KVM_HAS_DEVICE_ATTR, KVMIO, 0xe3, kvm_device_attr);

struct GuestMem {
    ptr: *mut u8,
    len: usize,
}

impl GuestMem {
    fn alloc(len: usize) -> Self {
        // SAFETY: Anonymous private mapping with null hint and non-zero page-aligned length.
        let raw = unsafe {
            mmap_anonymous(
                std::ptr::null_mut(),
                len,
                ProtFlags::READ | ProtFlags::WRITE,
                MapFlags::PRIVATE,
            )
        }
        .unwrap();
        Self {
            ptr: raw.cast::<u8>(),
            len,
        }
    }

    fn write_at(&mut self, offset: usize, bytes: &[u8]) {
        assert!(offset + bytes.len() <= self.len);
        // SAFETY: Range `[offset, offset + bytes.len())` lies inside the valid mapping.
        unsafe {
            copy_nonoverlapping(bytes.as_ptr(), self.ptr.add(offset), bytes.len());
        }
    }

    fn read_u32_le(&self, offset: usize) -> u32 {
        assert!(offset + 4 <= self.len);
        // SAFETY: Range `[offset, offset + 4)` lies inside the valid mapping and vCPUs are stopped.
        let bytes = unsafe { slice::from_raw_parts(self.ptr.add(offset), 4) };
        u32::from_le_bytes(bytes.try_into().unwrap())
    }
}

impl Drop for GuestMem {
    fn drop(&mut self) {
        // SAFETY: `self.ptr` and `self.len` come from `mmap_anonymous` and are unmapped once.
        unsafe {
            munmap(self.ptr.cast(), self.len).unwrap();
        }
    }
}

fn create_vm_with_ram(mem: &GuestMem, guest_phys_addr: u64) -> (Kvm, VmFd) {
    let kvm = Kvm::new().unwrap();
    let vm = kvm.create_vm().unwrap();
    vm.set_identity_map_address(KVM_IDENTITY_MAP_START.raw())
        .unwrap();
    vm.set_tss_address(usize::try_from(KVM_TSS_START.raw()).unwrap())
        .unwrap();

    let region = kvm_userspace_memory_region {
        slot: 0,
        flags: 0,
        guest_phys_addr,
        memory_size: mem.len as u64,
        userspace_addr: mem.ptr as u64,
    };
    // SAFETY: Caller keeps `mem` alive longer than `vm`.
    unsafe { vm.set_user_memory_region(region) }.unwrap();

    vm.create_irq_chip().unwrap();
    vm.create_pit2(kvm_pit_config {
        flags: KVM_PIT_SPEAKER_DUMMY,
        ..Default::default()
    })
    .unwrap();
    (kvm, vm)
}

fn create_cpuid_vcpu(kvm: &Kvm, vm: &VmFd, id: u64, rip: u64) -> VcpuFd {
    let vcpu = vm.create_vcpu(id).unwrap();
    let cpuid = kvm.get_supported_cpuid(KVM_MAX_CPUID_ENTRIES).unwrap();
    vcpu.set_cpuid2(&cpuid).unwrap();

    let mut sregs = vcpu.get_sregs().unwrap();
    sregs.cs.base = 0;
    sregs.cs.selector = 0;
    sregs.ss.base = 0;
    sregs.ss.selector = 0;
    sregs.ds.base = 0;
    sregs.ds.selector = 0;
    vcpu.set_sregs(&sregs).unwrap();

    let mut regs = vcpu.get_regs().unwrap();
    regs.rip = rip;
    regs.rsp = 0x1f00;
    regs.rflags = 2;
    vcpu.set_regs(&regs).unwrap();
    vcpu
}

fn has_tsc_offset_attr(vcpu: &VcpuFd) -> bool {
    let attr = kvm_device_attr {
        group: KVM_VCPU_TSC_CTRL,
        attr: u64::from(KVM_VCPU_TSC_OFFSET),
        ..Default::default()
    };
    // SAFETY: Valid vCPU fd and `KVM_HAS_DEVICE_ATTR` ignores `addr`.
    unsafe { ioctl_with_ref(vcpu, KVM_HAS_DEVICE_ATTR(), &attr) == 0 }
}

fn get_tsc_offset(vcpu: &VcpuFd) -> u64 {
    let mut offset = 0u64;
    let attr = kvm_device_attr {
        group: KVM_VCPU_TSC_CTRL,
        attr: u64::from(KVM_VCPU_TSC_OFFSET),
        addr: std::ptr::from_mut(&mut offset) as u64,
        ..Default::default()
    };
    // SAFETY: `offset` is a live writable `u64` for the duration of the ioctl.
    let ret = unsafe { ioctl_with_ref(vcpu, KVM_GET_DEVICE_ATTR(), &attr) };
    assert_eq!(ret, 0, "KVM_GET_DEVICE_ATTR(KVM_VCPU_TSC_OFFSET) failed");
    offset
}

fn set_tsc_offset(vcpu: &VcpuFd, offset: u64) {
    let attr = kvm_device_attr {
        group: KVM_VCPU_TSC_CTRL,
        attr: u64::from(KVM_VCPU_TSC_OFFSET),
        addr: std::ptr::from_ref(&offset) as u64,
        ..Default::default()
    };
    // SAFETY: `offset` is a live readable `u64` for the duration of the ioctl.
    let ret = unsafe { ioctl_with_ref(vcpu, KVM_SET_DEVICE_ATTR(), &attr) };
    assert_eq!(ret, 0, "KVM_SET_DEVICE_ATTR(KVM_VCPU_TSC_OFFSET) failed");
}

fn get_msr(vcpu: &VcpuFd, index: u32) -> u64 {
    let mut msrs = Msrs::from_entries(&[kvm_msr_entry {
        index,
        ..Default::default()
    }])
    .unwrap();
    let n = vcpu.get_msrs(&mut msrs).unwrap();
    assert_eq!(n, 1);
    msrs.as_slice()[0].data
}

fn set_msr(vcpu: &VcpuFd, index: u32, data: u64) {
    let msrs = Msrs::from_entries(&[kvm_msr_entry {
        index,
        data,
        ..Default::default()
    }])
    .unwrap();
    let n = vcpu.set_msrs(&msrs).unwrap();
    assert_eq!(n, 1);
}

fn lapic_read_reg(lapic: &kvm_lapic_state, offset: usize) -> u32 {
    let bytes: [u8; 4] = [
        lapic.regs[offset] as u8,
        lapic.regs[offset + 1] as u8,
        lapic.regs[offset + 2] as u8,
        lapic.regs[offset + 3] as u8,
    ];
    u32::from_le_bytes(bytes)
}

fn lapic_write_reg(lapic: &mut kvm_lapic_state, offset: usize, val: u32) {
    let bytes = val.to_le_bytes();
    for (i, byte) in bytes.into_iter().enumerate() {
        lapic.regs[offset + i] = byte as i8;
    }
}

fn lapic_irr_has_vector(lapic: &kvm_lapic_state, vector: u8) -> bool {
    let word_idx = usize::from(vector / 32);
    let bit_idx = u32::from(vector % 32);
    let word = lapic_read_reg(lapic, APIC_IRR_OFFSET + word_idx * 0x10);
    (word & (1u32 << bit_idx)) != 0
}

fn get_pic_master(vm: &VmFd) -> kvm_irqchip {
    let mut chip = kvm_irqchip {
        chip_id: KVM_IRQCHIP_PIC_MASTER,
        ..Default::default()
    };
    vm.get_irqchip(&mut chip).unwrap();
    chip
}

fn clear_pic_master_irr(vm: &VmFd) {
    let mut chip = get_pic_master(vm);
    chip.chip.pic.irr = 0;
    vm.set_irqchip(&chip).unwrap();
}

fn pic_master_irr(vm: &VmFd) -> u8 {
    let chip = get_pic_master(vm);
    // SAFETY: `chip_id == KVM_IRQCHIP_PIC_MASTER` selects the `pic` union variant.
    unsafe { chip.chip.pic.irr }
}

/// Installs a real-mode program at GPA `0x1000` (`sti; jmp $`) that stays in guest mode without
/// `hlt`, plus an interrupt handler for `vector` at GPA `0x1100`.
fn install_real_mode_busy_irq_guest(mem: &mut GuestMem, vector: u8) {
    let ivt_off = usize::from(vector) * 4;
    mem.write_at(ivt_off, &[0x00, 0x11, 0x00, 0x00]);
    mem.write_at(0x1000, &[0xfb, 0xeb, 0xfe]);
    mem.write_at(0x1100, &[0xba, 0xf8, 0x03, 0xb0, vector, 0xee, 0xcf]);
}

fn pin_current_thread_to_current_cpu() {
    // SAFETY: `sched_getcpu` takes no arguments and returns a valid CPU index or -1.
    let cpu = unsafe { libc::sched_getcpu() };
    assert!(cpu >= 0, "sched_getcpu failed");
    // SAFETY: Zero-initialized `cpu_set_t` is valid before calling `CPU_SET`.
    let mut set: libc::cpu_set_t = unsafe { std::mem::zeroed() };
    // SAFETY: `cpu` is a valid non-negative CPU index within the host CPU set.
    unsafe {
        libc::CPU_SET(cpu as usize, &mut set);
        assert_eq!(
            libc::sched_setaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &set),
            0,
            "sched_setaffinity failed"
        );
    }
}

/// Installs a real-mode program at GPA `0x1000` (`sti; hlt; jmp $`) and an interrupt handler for
/// `vector` at GPA `0x1100` (`mov dx, 0x3f8; mov al, vector; out dx, al; iret`).
fn install_real_mode_irq_guest(mem: &mut GuestMem, vector: u8) {
    // IVT entry for `vector` at `vector * 4`: offset 0x1100, segment 0x0000.
    let ivt_off = usize::from(vector) * 4;
    mem.write_at(ivt_off, &[0x00, 0x11, 0x00, 0x00]);

    // Main loop at 0x1000: sti; hlt; jmp $-2 (halts again after returning from ISR if needed).
    mem.write_at(0x1000, &[0xfb, 0xf4, 0xeb, 0xfd]);

    // ISR at 0x1100: mov dx, 0x3f8; mov al, vector; out dx, al; iret
    mem.write_at(0x1100, &[0xba, 0xf8, 0x03, 0xb0, vector, 0xee, 0xcf]);
}

#[test]
fn freeze_clock_and_shift_tsc_offset_preserves_master_clock() {
    let mut mem = GuestMem::alloc(0x2000);
    // Simple marker exit at GPA 0x1000: mov dx, 0x3f8; out dx, al; jmp $
    mem.write_at(0x0000, &[0xba, 0xf8, 0x03, 0xee, 0xeb, 0xfe]);

    let (kvm, vm) = create_vm_with_ram(&mem, 0x1000);
    let mut vcpu0 = create_cpuid_vcpu(&kvm, &vm, 0, 0x1000);
    let vcpu1 = create_cpuid_vcpu(&kvm, &vm, 1, 0x1000);
    assert!(has_tsc_offset_attr(&vcpu0));

    // KVM_KVMCLOCK_CTRL must fail with EINVAL before pvclock is activated.
    let err = vcpu0.kvmclock_ctrl().unwrap_err();
    assert_eq!(err.errno(), libc::EINVAL);

    // Activate kvmclock on vCPU 0 (GPA 0x1800 | enable bit) and confirm KVM_KVMCLOCK_CTRL works.
    set_msr(&vcpu0, MSR_KVM_SYSTEM_TIME_NEW, 0x1801);
    vcpu0.kvmclock_ctrl().unwrap();

    // Run vCPU 0 briefly until its PIO exit so masterclock/pvclock state is live.
    match vcpu0.run().unwrap() {
        VcpuExit::IoOut(0x3f8, _) => {}
        other => panic!("expected initial IoOut, got {other:?}"),
    }

    // Capture pause-time anchor.
    let offset0_pause = get_tsc_offset(&vcpu0);
    let offset1_pause = get_tsc_offset(&vcpu1);
    assert_eq!(offset0_pause, offset1_pause);

    let tsc0_pause = get_msr(&vcpu0, MSR_IA32_TSC);
    let clock_pause = vm.get_clock().unwrap();
    let expected_flags = KVM_CLOCK_TSC_STABLE | KVM_CLOCK_HOST_TSC | KVM_CLOCK_REALTIME;
    assert_eq!(clock_pause.flags & expected_flags, expected_flags);
    assert_ne!(clock_pause.host_tsc, 0);
    assert_ne!(clock_pause.realtime, 0);

    // Simulate a 60 ms pause.
    thread::sleep(Duration::from_millis(60));

    // Before adjustment, both kvmclock and guest TSC advanced by ~60 ms.
    let clock_before_fix = vm.get_clock().unwrap();
    let elapsed_ns = clock_before_fix.clock.saturating_sub(clock_pause.clock);
    assert!(
        elapsed_ns >= 50_000_000,
        "expected kvmclock to advance while paused, got {elapsed_ns} ns"
    );

    // Compute a single VM-wide TSC delta from vCPU 0 and shift all vCPUs equally.
    let tsc0_now = get_msr(&vcpu0, MSR_IA32_TSC);
    let delta_tsc = tsc0_now.wrapping_sub(tsc0_pause);
    let new_offset0 = offset0_pause.wrapping_sub(delta_tsc);
    let new_offset1 = offset1_pause.wrapping_sub(delta_tsc);
    assert_eq!(new_offset0, new_offset1);

    set_tsc_offset(&vcpu0, new_offset0);
    set_tsc_offset(&vcpu1, new_offset1);

    // Shifting TSC_OFFSET alone does NOT freeze kvmclock (offset cancels in kvmclock).
    let clock_after_tsc_only = vm.get_clock().unwrap();
    let elapsed_after_tsc_only = clock_after_tsc_only.clock.saturating_sub(clock_pause.clock);
    assert!(
        elapsed_after_tsc_only >= 50_000_000,
        "expected kvmclock to still reflect pause before KVM_SET_CLOCK, got {elapsed_after_tsc_only} ns"
    );

    // Now call KVM_SET_CLOCK with KVM_CLOCK_REALTIME cleared to freeze kvmclock.
    let frozen_clock = kvm_clock_data {
        clock: clock_pause.clock,
        flags: 0,
        ..Default::default()
    };
    vm.set_clock(&frozen_clock).unwrap();

    // Master clock and TSC_STABLE must be immediately preserved across both vCPUs.
    let clock_after_freeze = vm.get_clock().unwrap();
    assert_eq!(clock_after_freeze.flags & expected_flags, expected_flags);
    let freeze_drift_ns = clock_after_freeze.clock.saturating_sub(clock_pause.clock);
    assert!(
        freeze_drift_ns < 20_000_000,
        "expected frozen kvmclock near pause anchor, drift={freeze_drift_ns} ns"
    );

    let tsc_khz = u64::from(vcpu0.get_tsc_khz().unwrap());
    let tsc0_resumed = get_msr(&vcpu0, MSR_IA32_TSC);
    let tsc1_resumed = get_msr(&vcpu1, MSR_IA32_TSC);
    let tsc0_drift_ns = tsc0_resumed.wrapping_sub(tsc0_pause) * 1_000_000 / tsc_khz;
    let tsc1_drift_ns = tsc1_resumed.wrapping_sub(tsc0_pause) * 1_000_000 / tsc_khz;
    assert!(
        tsc0_drift_ns < 20_000_000 && tsc1_drift_ns < 20_000_000,
        "expected frozen guest TSC on both vCPUs, drift0={tsc0_drift_ns} ns, drift1={tsc1_drift_ns} ns"
    );
    assert_eq!(get_tsc_offset(&vcpu0), get_tsc_offset(&vcpu1));

    // Contrast: calling KVM_SET_CLOCK with KVM_CLOCK_REALTIME advances kvmclock by elapsed wall time.
    let mut advance_clock = clock_pause;
    advance_clock.flags = KVM_CLOCK_REALTIME;
    vm.set_clock(&advance_clock).unwrap();
    let clock_after_advance = vm.get_clock().unwrap();
    let advance_delta_ns = clock_after_advance.clock.saturating_sub(clock_pause.clock);
    assert!(
        advance_delta_ns >= 50_000_000,
        "expected KVM_CLOCK_REALTIME to advance kvmclock, delta={advance_delta_ns} ns"
    );

    eprintln!(
        "freeze_clock_and_tsc: flags={:#x}, elapsed={}ms, after_tsc_only={}ms, freeze_drift={}us, tsc0_drift={}us, advance={}ms",
        clock_after_freeze.flags,
        elapsed_ns / 1_000_000,
        elapsed_after_tsc_only / 1_000_000,
        freeze_drift_ns / 1_000,
        tsc0_drift_ns / 1_000,
        advance_delta_ns / 1_000_000,
    );
}

#[test]
fn tsc_deadline_expiry_while_parked_and_rearm_after_tsc_shift() {
    let vector: u8 = 0x40;

    // Check host CPUID supports TSC_DEADLINE_TIMER.
    let kvm_probe = Kvm::new().unwrap();
    let cpuid_probe = kvm_probe
        .get_supported_cpuid(KVM_MAX_CPUID_ENTRIES)
        .unwrap();
    let has_tsc_deadline = cpuid_probe
        .as_slice()
        .iter()
        .any(|e| e.function == 1 && (e.ecx & CPUID_FEAT_ECX_TSC_DEADLINE) != 0);
    assert!(has_tsc_deadline, "host KVM does not expose TSC_DEADLINE");

    // Case A: shift TSC_OFFSET without rewriting MSR_IA32_TSC_DEADLINE -> fires immediately.
    // Use a busy-looping guest so VMX `vcpu_block` cannot accidentally re-arm via `sw_timer`.
    let premature_elapsed = {
        let mut mem = GuestMem::alloc(0x2000);
        install_real_mode_busy_irq_guest(&mut mem, vector);
        let (kvm, vm) = create_vm_with_ram(&mem, 0x0000);
        let mut vcpu = create_cpuid_vcpu(&kvm, &vm, 0, 0x1000);

        let mut lapic = vcpu.get_lapic().unwrap();
        lapic_write_reg(&mut lapic, APIC_SPIV_OFFSET, APIC_SPIV_SW_ENABLE | 0xff);
        lapic_write_reg(
            &mut lapic,
            APIC_LVTT_OFFSET,
            APIC_LVT_TIMER_TSCDEADLINE | u32::from(vector),
        );
        vcpu.set_lapic(&lapic).unwrap();

        let tsc_khz = u64::from(vcpu.get_tsc_khz().unwrap());
        let offset_pause = get_tsc_offset(&vcpu);
        let tsc_pause = get_msr(&vcpu, MSR_IA32_TSC);
        let deadline = tsc_pause.wrapping_add(50 * tsc_khz); // 50 ms ahead
        set_msr(&vcpu, MSR_IA32_TSC_DEADLINE, deadline);

        // Sleep longer than 50 ms while parked in userspace.
        thread::sleep(Duration::from_millis(80));

        // While parked, APIC_IRR must NOT be modified and MSR_IA32_TSC_DEADLINE must stay intact.
        let lapic_parked = vcpu.get_lapic().unwrap();
        assert!(
            !lapic_irr_has_vector(&lapic_parked, vector),
            "expected APIC_IRR to remain clear while vCPU is parked"
        );
        assert_eq!(get_msr(&vcpu, MSR_IA32_TSC_DEADLINE), deadline);

        // Shift TSC_OFFSET back to pause time WITHOUT rewriting MSR_IA32_TSC_DEADLINE.
        let tsc_now = get_msr(&vcpu, MSR_IA32_TSC);
        let delta_tsc = tsc_now.wrapping_sub(tsc_pause);
        set_tsc_offset(&vcpu, offset_pause.wrapping_sub(delta_tsc));

        let start = Instant::now();
        match vcpu.run().unwrap() {
            VcpuExit::IoOut(0x3f8, data) => assert_eq!(data, [vector]),
            other => panic!("expected timer ISR IoOut, got {other:?}"),
        }
        start.elapsed()
    };

    assert!(
        premature_elapsed < Duration::from_millis(25),
        "expected premature firing without MSR rewrite, elapsed={premature_elapsed:?}"
    );

    // Case B: let timer expire while parked, then shift TSC_OFFSET and rewrite MSR_IA32_TSC_DEADLINE.
    let rearmed_after_expiry_elapsed = {
        let mut mem = GuestMem::alloc(0x2000);
        install_real_mode_irq_guest(&mut mem, vector);
        let (kvm, vm) = create_vm_with_ram(&mem, 0x0000);
        let mut vcpu = create_cpuid_vcpu(&kvm, &vm, 0, 0x1000);

        let mut lapic = vcpu.get_lapic().unwrap();
        lapic_write_reg(&mut lapic, APIC_SPIV_OFFSET, APIC_SPIV_SW_ENABLE | 0xff);
        lapic_write_reg(
            &mut lapic,
            APIC_LVTT_OFFSET,
            APIC_LVT_TIMER_TSCDEADLINE | u32::from(vector),
        );
        vcpu.set_lapic(&lapic).unwrap();

        let tsc_khz = u64::from(vcpu.get_tsc_khz().unwrap());
        let offset_pause = get_tsc_offset(&vcpu);
        let tsc_pause = get_msr(&vcpu, MSR_IA32_TSC);
        let deadline = tsc_pause.wrapping_add(60 * tsc_khz); // 60 ms ahead
        set_msr(&vcpu, MSR_IA32_TSC_DEADLINE, deadline);

        thread::sleep(Duration::from_millis(85));

        let lapic_parked = vcpu.get_lapic().unwrap();
        assert!(!lapic_irr_has_vector(&lapic_parked, vector));
        assert_eq!(get_msr(&vcpu, MSR_IA32_TSC_DEADLINE), deadline);

        // Shift TSC_OFFSET back, then rewrite MSR_IA32_TSC_DEADLINE to clear pending and re-arm.
        let tsc_now = get_msr(&vcpu, MSR_IA32_TSC);
        let delta_tsc = tsc_now.wrapping_sub(tsc_pause);
        set_tsc_offset(&vcpu, offset_pause.wrapping_sub(delta_tsc));
        set_msr(&vcpu, MSR_IA32_TSC_DEADLINE, deadline);

        let start = Instant::now();
        match vcpu.run().unwrap() {
            VcpuExit::IoOut(0x3f8, data) => assert_eq!(data, [vector]),
            other => panic!("expected re-armed timer ISR IoOut, got {other:?}"),
        }
        start.elapsed()
    };

    assert!(
        rearmed_after_expiry_elapsed >= Duration::from_millis(40),
        "expected re-armed deadline (~60 ms) after rewrite, elapsed={rearmed_after_expiry_elapsed:?}"
    );

    // Case C: cancel at pause (`MSR_IA32_TSC_DEADLINE = 0`), sleep, shift TSC_OFFSET, restore MSR.
    let cancelled_then_restored_elapsed = {
        let mut mem = GuestMem::alloc(0x2000);
        install_real_mode_irq_guest(&mut mem, vector);
        let (kvm, vm) = create_vm_with_ram(&mem, 0x0000);
        let mut vcpu = create_cpuid_vcpu(&kvm, &vm, 0, 0x1000);

        let mut lapic = vcpu.get_lapic().unwrap();
        lapic_write_reg(&mut lapic, APIC_SPIV_OFFSET, APIC_SPIV_SW_ENABLE | 0xff);
        lapic_write_reg(
            &mut lapic,
            APIC_LVTT_OFFSET,
            APIC_LVT_TIMER_TSCDEADLINE | u32::from(vector),
        );
        vcpu.set_lapic(&lapic).unwrap();

        let tsc_khz = u64::from(vcpu.get_tsc_khz().unwrap());
        let offset_pause = get_tsc_offset(&vcpu);
        let tsc_pause = get_msr(&vcpu, MSR_IA32_TSC);
        let deadline = tsc_pause.wrapping_add(60 * tsc_khz); // 60 ms ahead
        set_msr(&vcpu, MSR_IA32_TSC_DEADLINE, deadline);

        // Disarm while paused.
        let saved_deadline = get_msr(&vcpu, MSR_IA32_TSC_DEADLINE);
        set_msr(&vcpu, MSR_IA32_TSC_DEADLINE, 0);

        thread::sleep(Duration::from_millis(85));

        // Shift TSC_OFFSET back and restore the saved deadline.
        let tsc_now = get_msr(&vcpu, MSR_IA32_TSC);
        let delta_tsc = tsc_now.wrapping_sub(tsc_pause);
        set_tsc_offset(&vcpu, offset_pause.wrapping_sub(delta_tsc));
        set_msr(&vcpu, MSR_IA32_TSC_DEADLINE, saved_deadline);

        let start = Instant::now();
        match vcpu.run().unwrap() {
            VcpuExit::IoOut(0x3f8, data) => assert_eq!(data, [vector]),
            other => panic!("expected restored timer ISR IoOut, got {other:?}"),
        }
        start.elapsed()
    };

    assert!(
        cancelled_then_restored_elapsed >= Duration::from_millis(40),
        "expected cancelled+restored deadline (~60 ms), elapsed={cancelled_then_restored_elapsed:?}"
    );

    eprintln!(
        "tsc_deadline: premature={premature_elapsed:?}, rearm_after_expiry={rearmed_after_expiry_elapsed:?}, cancel_then_restore={cancelled_then_restored_elapsed:?}",
    );
}

#[test]
fn lapic_oneshot_tmcct_decays_while_parked_and_saved_lapic_restores_it() {
    let vector: u8 = 0x41;
    let mut mem = GuestMem::alloc(0x2000);
    install_real_mode_irq_guest(&mut mem, vector);
    let (kvm, vm) = create_vm_with_ram(&mem, 0x0000);
    let mut vcpu = create_cpuid_vcpu(&kvm, &vm, 0, 0x1000);

    // Program one-shot LAPIC timer: 60 ms at 1 GHz APIC bus clock (divide by 1).
    let initial_count = 60_000_000u32;
    let mut lapic = vcpu.get_lapic().unwrap();
    lapic_write_reg(&mut lapic, APIC_SPIV_OFFSET, APIC_SPIV_SW_ENABLE | 0xff);
    lapic_write_reg(
        &mut lapic,
        APIC_LVTT_OFFSET,
        APIC_LVT_TIMER_ONESHOT | u32::from(vector),
    );
    lapic_write_reg(&mut lapic, APIC_TDCR_OFFSET, APIC_TDCR_DIV_1);
    lapic_write_reg(&mut lapic, APIC_TMICT_OFFSET, initial_count);
    lapic_write_reg(&mut lapic, APIC_TMCCT_OFFSET, initial_count);
    vcpu.set_lapic(&lapic).unwrap();

    // Immediate snapshot captures the true remaining TMCCT.
    let lapic_at_pause = vcpu.get_lapic().unwrap();
    let tmcct_at_pause = lapic_read_reg(&lapic_at_pause, APIC_TMCCT_OFFSET);
    assert!(
        tmcct_at_pause > 40_000_000,
        "expected ~60M remaining ticks at pause, got {tmcct_at_pause}"
    );

    // Park in userspace longer than 60 ms.
    thread::sleep(Duration::from_millis(85));

    // Late KVM_GET_LAPIC sees TMCCT decayed to 0 while APIC_IRR is still untouched.
    let lapic_late = vcpu.get_lapic().unwrap();
    assert!(!lapic_irr_has_vector(&lapic_late, vector));
    assert_eq!(
        lapic_read_reg(&lapic_late, APIC_TMICT_OFFSET),
        initial_count
    );
    assert_eq!(lapic_read_reg(&lapic_late, APIC_TMCCT_OFFSET), 0);

    // Restoring the pause-time LAPIC state clears pending and re-arms the remaining countdown.
    vcpu.set_lapic(&lapic_at_pause).unwrap();
    let lapic_after_restore = vcpu.get_lapic().unwrap();
    let tmcct_restored = lapic_read_reg(&lapic_after_restore, APIC_TMCCT_OFFSET);
    assert!(
        tmcct_restored > 40_000_000,
        "expected restored TMCCT > 40M, got {tmcct_restored}"
    );

    let start = Instant::now();
    match vcpu.run().unwrap() {
        VcpuExit::IoOut(0x3f8, data) => assert_eq!(data, [vector]),
        other => panic!("expected one-shot ISR IoOut, got {other:?}"),
    }
    let elapsed = start.elapsed();
    assert!(
        elapsed >= Duration::from_millis(35),
        "expected restored one-shot (~60 ms), elapsed={elapsed:?}"
    );

    eprintln!(
        "lapic_oneshot: tmcct_at_pause={tmcct_at_pause}, tmcct_late=0, tmcct_restored={tmcct_restored}, elapsed={elapsed:?}",
    );
}

#[test]
fn lapic_oneshot_zero_tmcct_set_lapic_causes_spurious_irq() {
    let vector: u8 = 0x42;
    let mut mem = GuestMem::alloc(0x2000);
    install_real_mode_irq_guest(&mut mem, vector);
    let (kvm, vm) = create_vm_with_ram(&mem, 0x0000);
    let mut vcpu = create_cpuid_vcpu(&kvm, &vm, 0, 0x1000);

    // Program a short 5 ms one-shot timer and deliver its legitimate interrupt.
    let initial_count = 5_000_000u32;
    let mut lapic = vcpu.get_lapic().unwrap();
    lapic_write_reg(&mut lapic, APIC_SPIV_OFFSET, APIC_SPIV_SW_ENABLE | 0xff);
    lapic_write_reg(
        &mut lapic,
        APIC_LVTT_OFFSET,
        APIC_LVT_TIMER_ONESHOT | u32::from(vector),
    );
    lapic_write_reg(&mut lapic, APIC_TDCR_OFFSET, APIC_TDCR_DIV_1);
    lapic_write_reg(&mut lapic, APIC_TMICT_OFFSET, initial_count);
    lapic_write_reg(&mut lapic, APIC_TMCCT_OFFSET, initial_count);
    vcpu.set_lapic(&lapic).unwrap();

    match vcpu.run().unwrap() {
        VcpuExit::IoOut(0x3f8, data) => assert_eq!(data, [vector]),
        other => panic!("expected first one-shot ISR IoOut, got {other:?}"),
    }

    // Acknowledge ISR by clearing ISR/IRR via the saved state: TMICT is still non-zero while
    // TMCCT is 0 after expiry.
    let mut lapic_after = vcpu.get_lapic().unwrap();
    assert_eq!(
        lapic_read_reg(&lapic_after, APIC_TMICT_OFFSET),
        initial_count
    );
    assert_eq!(lapic_read_reg(&lapic_after, APIC_TMCCT_OFFSET), 0);
    // Clear ISR so the guest can accept another vector 0x42 interrupt after KVM_SET_LAPIC.
    for i in 0..8 {
        lapic_write_reg(&mut lapic_after, 0x100 + i * 0x10, 0);
    }

    // Replaying this (TMICT > 0, TMCCT == 0) state via KVM_SET_LAPIC injects a spurious IRQ.
    vcpu.set_lapic(&lapic_after).unwrap();
    let start = Instant::now();
    match vcpu.run().unwrap() {
        VcpuExit::IoOut(0x3f8, data) => assert_eq!(data, [vector]),
        other => panic!("expected spurious one-shot ISR IoOut, got {other:?}"),
    }
    let elapsed = start.elapsed();
    assert!(
        elapsed < Duration::from_millis(25),
        "expected immediate spurious one-shot IRQ, elapsed={elapsed:?}"
    );
    eprintln!("lapic_oneshot_zero_tmcct: spurious_irq_elapsed={elapsed:?}");
}

#[test]
fn pit2_mode_0xff_stops_background_irq_and_mode_0_rearms_spurious_irq() {
    let mem = GuestMem::alloc(0x1000);
    let (_kvm, vm) = create_vm_with_ram(&mem, 0x1000);

    // Fresh PIT2 starts in disabled mode 0xff.
    let initial_pit = vm.get_pit2().unwrap();
    assert_eq!(initial_pit.channels[0].mode, 0xff);
    assert_eq!(pic_master_irr(&vm) & 1, 0);

    // 1. Periodic mode 2 (~1 ms period): background kvm-pit thread mutates PIC IRR while parked.
    let mut periodic_pit = initial_pit;
    periodic_pit.channels[0].mode = 2;
    periodic_pit.channels[0].count = 1193;
    periodic_pit.channels[0].gate = 1;
    vm.set_pit2(&periodic_pit).unwrap();

    thread::sleep(Duration::from_millis(20));
    assert_eq!(
        pic_master_irr(&vm) & 1,
        1,
        "expected background kvm-pit thread to assert PIC IRQ 0 while parked"
    );

    // 2. Setting mode = 0xff destroys the hrtimer and flushes kvm-pit work.
    let mut stopped_pit = periodic_pit;
    stopped_pit.channels[0].mode = 0xff;
    vm.set_pit2(&stopped_pit).unwrap();

    clear_pic_master_irr(&vm);
    thread::sleep(Duration::from_millis(25));
    assert_eq!(
        pic_master_irr(&vm) & 1,
        0,
        "expected PIT mode=0xff to stop background IRQ 0 delivery"
    );

    // 3. One-shot mode 0 (~1 ms): once expired, count_load_time is still 0 for channel 0, and
    //    replaying the saved kvm_pit_state2 via KVM_SET_PIT2 fires a spurious IRQ 0.
    let mut oneshot_pit = initial_pit;
    oneshot_pit.channels[0].mode = 0;
    oneshot_pit.channels[0].count = 1193;
    oneshot_pit.channels[0].gate = 1;
    vm.set_pit2(&oneshot_pit).unwrap();

    thread::sleep(Duration::from_millis(15));
    assert_eq!(pic_master_irr(&vm) & 1, 1);

    let saved_expired_pit: kvm_pit_state2 = vm.get_pit2().unwrap();
    assert_eq!(saved_expired_pit.channels[0].mode, 0);
    assert_eq!(
        saved_expired_pit.channels[0].count_load_time, 0,
        "KVM does not populate count_load_time for PIT channel 0"
    );

    // Clear IRR and verify the expired one-shot is genuinely idle.
    clear_pic_master_irr(&vm);
    thread::sleep(Duration::from_millis(15));
    assert_eq!(pic_master_irr(&vm) & 1, 0);

    // Replaying saved_expired_pit directly re-arms the one-shot and injects a spurious IRQ 0.
    vm.set_pit2(&saved_expired_pit).unwrap();
    thread::sleep(Duration::from_millis(15));
    assert_eq!(
        pic_master_irr(&vm) & 1,
        1,
        "expected KVM_SET_PIT2 with mode=0 to inject a spurious IRQ 0"
    );

    // Rewriting expired mode=0 to mode=0xff avoids the spurious IRQ 0.
    let mut fixed_pit = saved_expired_pit;
    fixed_pit.channels[0].mode = 0xff;
    vm.set_pit2(&fixed_pit).unwrap();
    clear_pic_master_irr(&vm);
    thread::sleep(Duration::from_millis(15));
    assert_eq!(pic_master_irr(&vm) & 1, 0);

    eprintln!(
        "pit2: periodic_mutated_irr=true, mode_0xff_stopped=true, ch0_count_load_time={}, mode0_spurious_reproduced=true",
        saved_expired_pit.channels[0].count_load_time,
    );
}

#[test]
fn wall_clock_msr_must_follow_set_clock() {
    let mem = GuestMem::alloc(0x1000);
    let (kvm, vm) = create_vm_with_ram(&mem, 0x1000);
    let vcpu = create_cpuid_vcpu(&kvm, &vm, 0, 0x1000);

    let wall_clock_gpa = 0x1800u64;
    let wall_clock_off = 0x800usize;
    let simulated_uptime_sec = 3600u64;
    let simulated_clock_ns = simulated_uptime_sec * 1_000_000_000;

    // Wrong order: write MSR_KVM_WALL_CLOCK_NEW before KVM_SET_CLOCK.
    set_msr(&vcpu, MSR_KVM_WALL_CLOCK_NEW, wall_clock_gpa);
    let wc_ver_wrong = mem.read_u32_le(wall_clock_off);
    let wc_sec_wrong = mem.read_u32_le(wall_clock_off + 4);
    assert_eq!(wc_ver_wrong % 2, 0);
    assert_ne!(wc_ver_wrong, 0);

    // Now set KVM clock to simulated uptime; this does NOT rewrite the guest wall_clock page.
    let clock_data = kvm_clock_data {
        clock: simulated_clock_ns,
        flags: 0,
        ..Default::default()
    };
    vm.set_clock(&clock_data).unwrap();
    let wc_sec_still_stale = mem.read_u32_le(wall_clock_off + 4);
    assert_eq!(wc_sec_still_stale, wc_sec_wrong);

    // Correct order: write MSR_KVM_WALL_CLOCK_NEW after KVM_SET_CLOCK.
    set_msr(&vcpu, MSR_KVM_WALL_CLOCK_NEW, wall_clock_gpa);
    let wc_ver_right = mem.read_u32_le(wall_clock_off);
    let wc_sec_right = mem.read_u32_le(wall_clock_off + 4);
    assert!(wc_ver_right > wc_ver_wrong);
    assert_eq!(wc_ver_right % 2, 0);

    let diff_sec = u64::from(wc_sec_wrong.wrapping_sub(wc_sec_right));
    assert!(
        (simulated_uptime_sec - 2..=simulated_uptime_sec + 2).contains(&diff_sec),
        "expected ~{simulated_uptime_sec}s boot epoch error from reversed order, got {diff_sec}s"
    );

    eprintln!(
        "wall_clock_order: wc_sec_wrong={wc_sec_wrong}, wc_sec_right={wc_sec_right}, diff_sec={diff_sec}",
    );
}

#[test]
fn tsc_deadline_unexpired_during_pause_fires_early_without_rewrite() {
    let vector: u8 = 0x43;

    // Run on a dedicated pinned thread so vcpu_load does not migrate CPUs and restart hv_timer,
    // and keep the guest busy-spinning (`sti; jmp $`) so `vcpu_block` does not switch to sw_timer.
    // Arm 140 ms ahead, pause 60 ms (unexpired), shift TSC_OFFSET back 60 ms:
    // without rewriting MSR_IA32_TSC_DEADLINE, hv_timer still fires ~60 ms early (~80 ms).
    let (early_elapsed, fixed_elapsed) = thread::spawn(move || {
        pin_current_thread_to_current_cpu();

        let early_elapsed = {
            let mut mem = GuestMem::alloc(0x2000);
            install_real_mode_busy_irq_guest(&mut mem, vector);
            let (kvm, vm) = create_vm_with_ram(&mem, 0x0000);
            let mut vcpu = create_cpuid_vcpu(&kvm, &vm, 0, 0x1000);

            let mut lapic = vcpu.get_lapic().unwrap();
            lapic_write_reg(&mut lapic, APIC_SPIV_OFFSET, APIC_SPIV_SW_ENABLE | 0xff);
            lapic_write_reg(
                &mut lapic,
                APIC_LVTT_OFFSET,
                APIC_LVT_TIMER_TSCDEADLINE | u32::from(vector),
            );
            vcpu.set_lapic(&lapic).unwrap();

            let tsc_khz = u64::from(vcpu.get_tsc_khz().unwrap());
            let offset_pause = get_tsc_offset(&vcpu);
            let tsc_pause = get_msr(&vcpu, MSR_IA32_TSC);
            let deadline = tsc_pause.wrapping_add(140 * tsc_khz);
            set_msr(&vcpu, MSR_IA32_TSC_DEADLINE, deadline);

            thread::sleep(Duration::from_millis(60));

            let tsc_now = get_msr(&vcpu, MSR_IA32_TSC);
            let delta_tsc = tsc_now.wrapping_sub(tsc_pause);
            set_tsc_offset(&vcpu, offset_pause.wrapping_sub(delta_tsc));

            let start = Instant::now();
            match vcpu.run().unwrap() {
                VcpuExit::IoOut(0x3f8, data) => assert_eq!(data, [vector]),
                other => panic!("expected early timer ISR IoOut, got {other:?}"),
            }
            start.elapsed()
        };

        let fixed_elapsed = {
            let mut mem = GuestMem::alloc(0x2000);
            install_real_mode_busy_irq_guest(&mut mem, vector);
            let (kvm, vm) = create_vm_with_ram(&mem, 0x0000);
            let mut vcpu = create_cpuid_vcpu(&kvm, &vm, 0, 0x1000);

            let mut lapic = vcpu.get_lapic().unwrap();
            lapic_write_reg(&mut lapic, APIC_SPIV_OFFSET, APIC_SPIV_SW_ENABLE | 0xff);
            lapic_write_reg(
                &mut lapic,
                APIC_LVTT_OFFSET,
                APIC_LVT_TIMER_TSCDEADLINE | u32::from(vector),
            );
            vcpu.set_lapic(&lapic).unwrap();

            let tsc_khz = u64::from(vcpu.get_tsc_khz().unwrap());
            let offset_pause = get_tsc_offset(&vcpu);
            let tsc_pause = get_msr(&vcpu, MSR_IA32_TSC);
            let deadline = tsc_pause.wrapping_add(140 * tsc_khz);
            set_msr(&vcpu, MSR_IA32_TSC_DEADLINE, deadline);

            thread::sleep(Duration::from_millis(60));

            let tsc_now = get_msr(&vcpu, MSR_IA32_TSC);
            let delta_tsc = tsc_now.wrapping_sub(tsc_pause);
            set_tsc_offset(&vcpu, offset_pause.wrapping_sub(delta_tsc));
            set_msr(&vcpu, MSR_IA32_TSC_DEADLINE, deadline);

            let start = Instant::now();
            match vcpu.run().unwrap() {
                VcpuExit::IoOut(0x3f8, data) => assert_eq!(data, [vector]),
                other => panic!("expected re-armed timer ISR IoOut, got {other:?}"),
            }
            start.elapsed()
        };

        (early_elapsed, fixed_elapsed)
    })
    .join()
    .unwrap();

    assert!(
        early_elapsed < Duration::from_millis(110),
        "expected unexpired deadline to fire ~60 ms early (~80 ms), elapsed={early_elapsed:?}"
    );
    assert!(
        fixed_elapsed >= Duration::from_millis(120),
        "expected re-armed unexpired deadline (~140 ms), elapsed={fixed_elapsed:?}"
    );

    eprintln!(
        "tsc_deadline_unexpired: early_without_rewrite={early_elapsed:?}, fixed_with_rewrite={fixed_elapsed:?}",
    );
}

#[test]
fn lapic_periodic_stop_at_pause_and_restore_preserves_remaining_phase() {
    let vector: u8 = 0x44;
    let mut mem = GuestMem::alloc(0x2000);
    install_real_mode_irq_guest(&mut mem, vector);
    let (kvm, vm) = create_vm_with_ram(&mem, 0x0000);
    let mut vcpu = create_cpuid_vcpu(&kvm, &vm, 0, 0x1000);

    // Program periodic LAPIC timer with 60 ms period.
    let period = 60_000_000u32;
    let mut lapic = vcpu.get_lapic().unwrap();
    lapic_write_reg(&mut lapic, APIC_SPIV_OFFSET, APIC_SPIV_SW_ENABLE | 0xff);
    lapic_write_reg(
        &mut lapic,
        APIC_LVTT_OFFSET,
        APIC_LVT_TIMER_PERIODIC | u32::from(vector),
    );
    lapic_write_reg(&mut lapic, APIC_TDCR_OFFSET, APIC_TDCR_DIV_1);
    lapic_write_reg(&mut lapic, APIC_TMICT_OFFSET, period);
    lapic_write_reg(&mut lapic, APIC_TMCCT_OFFSET, period);
    vcpu.set_lapic(&lapic).unwrap();

    // Capture phase at pause and stop the periodic hrtimer by writing TMICT = 0.
    let lapic_at_pause = vcpu.get_lapic().unwrap();
    let tmcct_at_pause = lapic_read_reg(&lapic_at_pause, APIC_TMCCT_OFFSET);
    assert!(tmcct_at_pause > 40_000_000);

    let mut lapic_stopped = lapic_at_pause;
    lapic_write_reg(&mut lapic_stopped, APIC_TMICT_OFFSET, 0);
    lapic_write_reg(&mut lapic_stopped, APIC_TMCCT_OFFSET, 0);
    vcpu.set_lapic(&lapic_stopped).unwrap();

    // Park longer than the period while stopped.
    thread::sleep(Duration::from_millis(85));
    let lapic_while_stopped = vcpu.get_lapic().unwrap();
    assert!(!lapic_irr_has_vector(&lapic_while_stopped, vector));
    assert_eq!(lapic_read_reg(&lapic_while_stopped, APIC_TMCCT_OFFSET), 0);

    // Restore saved LAPIC state on resume: first tick arrives after the saved remaining phase.
    vcpu.set_lapic(&lapic_at_pause).unwrap();
    let start = Instant::now();
    match vcpu.run().unwrap() {
        VcpuExit::IoOut(0x3f8, data) => assert_eq!(data, [vector]),
        other => panic!("expected restored periodic ISR IoOut, got {other:?}"),
    }
    let elapsed = start.elapsed();
    assert!(
        elapsed >= Duration::from_millis(35),
        "expected restored periodic tick after ~60 ms, elapsed={elapsed:?}"
    );
    eprintln!("lapic_periodic: tmcct_at_pause={tmcct_at_pause}, restored_first_tick={elapsed:?}",);
}

#[test]
fn set_clock_after_tsc_offset_align_restores_master_clock() {
    let mem = GuestMem::alloc(0x1000);
    let (kvm, vm) = create_vm_with_ram(&mem, 0x1000);
    let vcpu0 = create_cpuid_vcpu(&kvm, &vm, 0, 0x1000);
    let vcpu1 = create_cpuid_vcpu(&kvm, &vm, 1, 0x1000);

    let tsc_khz = u64::from(vcpu0.get_tsc_khz().unwrap());
    // Force mismatched TSCs (> 2 s apart so legacy 1 s slop heuristic does not match them).
    set_msr(&vcpu0, MSR_IA32_TSC, 10_000 * tsc_khz);
    set_msr(&vcpu1, MSR_IA32_TSC, 15_000 * tsc_khz);

    // Calling KVM_SET_CLOCK before aligning TSC offsets leaves masterclock disabled.
    let clock_data = kvm_clock_data {
        clock: 10_000_000_000,
        flags: 0,
        ..Default::default()
    };
    vm.set_clock(&clock_data).unwrap();
    let clock_before_align = vm.get_clock().unwrap();
    assert_eq!(
        clock_before_align.flags & KVM_CLOCK_TSC_STABLE,
        0,
        "expected master clock disabled while vCPU TSC offsets are mismatched"
    );

    // Align both vCPUs to the same KVM_VCPU_TSC_OFFSET, then call KVM_SET_CLOCK.
    let aligned_offset = get_tsc_offset(&vcpu0);
    set_tsc_offset(&vcpu0, aligned_offset);
    set_tsc_offset(&vcpu1, aligned_offset);
    vm.set_clock(&clock_data).unwrap();

    let clock_after_align = vm.get_clock().unwrap();
    let expected_flags = KVM_CLOCK_TSC_STABLE | KVM_CLOCK_HOST_TSC | KVM_CLOCK_REALTIME;
    assert_eq!(
        clock_after_align.flags & expected_flags,
        expected_flags,
        "expected master clock restored immediately after TSC offset alignment + KVM_SET_CLOCK"
    );
    eprintln!(
        "tsc_align_master_clock: flags_before={:#x}, flags_after={:#x}",
        clock_before_align.flags, clock_after_align.flags,
    );
}

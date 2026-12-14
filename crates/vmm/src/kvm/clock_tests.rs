//! Kernel ABI probes locking x86 clock, TSC offset, LAPIC timer, PIT2, and wall-clock MSR facts
//! against real `/dev/kvm`.

use std::ptr::copy_nonoverlapping;
use std::time::Duration;
use std::{slice, thread};

use kvm_bindings::{
    KVM_CLOCK_HOST_TSC, KVM_CLOCK_REALTIME, KVM_CLOCK_TSC_STABLE, KVM_MAX_CPUID_ENTRIES,
    KVM_PIT_SPEAKER_DUMMY, KVM_VCPU_TSC_CTRL, KVM_VCPU_TSC_OFFSET, KVMIO, Msrs, kvm_clock_data,
    kvm_device_attr, kvm_msr_entry, kvm_pit_config, kvm_userspace_memory_region,
};
use kvm_ioctls::{Kvm, VcpuExit, VcpuFd, VmFd};
use rustix::mm::{MapFlags, ProtFlags, mmap_anonymous, munmap};
use vmm_sys_util::ioctl::ioctl_with_ref;
use vmm_sys_util::ioctl_iow_nr;

use crate::arch::x86_64::layout::{KVM_IDENTITY_MAP_START, KVM_TSS_START};

const MSR_IA32_TSC: u32 = 0x10;
const MSR_KVM_WALL_CLOCK_NEW: u32 = 0x4b56_4d00;
const MSR_KVM_SYSTEM_TIME_NEW: u32 = 0x4b56_4d01;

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

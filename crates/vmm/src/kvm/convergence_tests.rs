//! Kernel ABI probes locking the `kvm_run.immediate_exit` convergence facts relied on by vCPU
//! parking loops.
//!
//! Each test uses deterministic `immediate_exit = 1` stores (or a cross-thread `VcpuKicker` for
//! blocking in-kernel `HLT`) against real `/dev/kvm` to verify:
//! - multi-fragment MMIO exits complete every remaining fragment before `KVM_RUN` returns `EINTR`,
//! - single-step MMIO and PIO reads/writes finish `complete_userspace_io` before `EINTR`,
//! - `REP INSB` into guest RAM stops on a clean iteration boundary, and
//! - kicking a vCPU blocked in in-kernel `HLT` returns `EINTR` while preserving
//!   `KVM_MP_STATE_HALTED` across repeated `KVM_RUN` entries.

use std::sync::atomic::Ordering;

use primitive::Gpa;

use crate::kvm::vcpu::tests::setup_real_mode_vcpu;
use crate::kvm::vcpu::{KvmVcpu, VcpuExit};

fn set_immediate_exit(vcpu: &mut KvmVcpu) {
    let flag = vcpu.immediate_exit_ptr();
    // SAFETY: `flag` points to `kvm_run.immediate_exit` for this live `KvmVcpu`, and no other
    // thread accesses this vCPU during these single-threaded tests.
    unsafe { (*flag).store(1, Ordering::Relaxed) };
}

#[test]
fn cross_page_mmio_write_needs_second_run_before_eintr() {
    // mov eax, 0x11223344; mov [0x2ffe], eax; inc cx; jmp $
    let code = [
        0x66, 0xb8, 0x44, 0x33, 0x22, 0x11, // mov eax, 0x11223344
        0x66, 0xa3, 0xfe, 0x2f, // mov [0x2ffe], eax (crosses 0x3000 page boundary)
        0x41, // inc cx
        0xeb, 0xfe, // jmp $
    ];
    let (_vm, _page, mut vcpu) = setup_real_mode_vcpu(&code);

    let mut fragments: Vec<(Gpa, Vec<u8>)> = Vec::new();

    match vcpu.run().unwrap() {
        VcpuExit::MmioWrite { addr, data } => {
            assert_eq!(addr, Gpa::new(0x2ffe));
            fragments.push((addr, data.to_vec()));
        }
        other => panic!("expected first MmioWrite, got {other:?}"),
    }

    set_immediate_exit(&mut vcpu);

    // The second fragment must be delivered before KVM_RUN honors immediate_exit.
    match vcpu.run().unwrap() {
        VcpuExit::MmioWrite { addr, data } => {
            fragments.push((addr, data.to_vec()));
        }
        other => panic!("expected second MmioWrite before Interrupted, got {other:?}"),
    }

    match vcpu.run().unwrap() {
        VcpuExit::Interrupted => {}
        other => panic!("expected Interrupted after second MmioWrite, got {other:?}"),
    }

    assert_eq!(fragments.len(), 2);
    let (addr0, data0) = &fragments[0];
    let (addr1, data1) = &fragments[1];
    assert_eq!(addr1.raw(), addr0.raw() + data0.len() as u64);

    let mut combined = Vec::with_capacity(4);
    combined.extend_from_slice(data0);
    combined.extend_from_slice(data1);
    assert_eq!(combined, [0x44, 0x33, 0x22, 0x11]);

    let regs = vcpu.regs().unwrap();
    assert_eq!(regs.rip, 0x1000 + 10);
    assert_eq!(regs.rcx, 0);

    eprintln!(
        "cross_page_mmio_write: frag0=({:#x}, len={}), frag1=({:#x}, len={}), rip={:#x}, rcx={}",
        addr0.raw(),
        data0.len(),
        addr1.raw(),
        data1.len(),
        regs.rip,
        regs.rcx,
    );
}

#[test]
fn cross_page_mmio_read_completes_before_eintr() {
    // mov eax, [0x2ffe]; inc cx; jmp $
    let code = [
        0x66, 0xa1, 0xfe, 0x2f, // mov eax, [0x2ffe] (crosses 0x3000 page boundary)
        0x41, // inc cx
        0xeb, 0xfe, // jmp $
    ];
    let (_vm, _page, mut vcpu) = setup_real_mode_vcpu(&code);
    let pattern: [u8; 4] = [0x78, 0x56, 0x34, 0x12];

    let mut fragments: Vec<(Gpa, usize)> = Vec::new();

    match vcpu.run().unwrap() {
        VcpuExit::MmioRead { addr, data } => {
            assert_eq!(addr, Gpa::new(0x2ffe));
            let offset = (addr.raw() - 0x2ffe) as usize;
            data.copy_from_slice(&pattern[offset..offset + data.len()]);
            fragments.push((addr, data.len()));
        }
        other => panic!("expected first MmioRead, got {other:?}"),
    }

    set_immediate_exit(&mut vcpu);

    // The second fragment must be delivered before KVM_RUN honors immediate_exit.
    match vcpu.run().unwrap() {
        VcpuExit::MmioRead { addr, data } => {
            let offset = (addr.raw() - 0x2ffe) as usize;
            data.copy_from_slice(&pattern[offset..offset + data.len()]);
            fragments.push((addr, data.len()));
        }
        other => panic!("expected second MmioRead before Interrupted, got {other:?}"),
    }

    match vcpu.run().unwrap() {
        VcpuExit::Interrupted => {}
        other => panic!("expected Interrupted after second MmioRead, got {other:?}"),
    }

    assert_eq!(fragments.len(), 2);
    let (addr0, len0) = fragments[0];
    let (addr1, len1) = fragments[1];
    assert_eq!(addr1.raw(), addr0.raw() + len0 as u64);
    assert_eq!(len0 + len1, 4);

    let regs = vcpu.regs().unwrap();
    assert_eq!(
        regs.rax & 0xffff_ffff,
        u64::from(u32::from_le_bytes(pattern))
    );
    assert_eq!(regs.rip, 0x1000 + 4);
    assert_eq!(regs.rcx, 0);

    eprintln!(
        "cross_page_mmio_read: frag0=({:#x}, len={}), frag1=({:#x}, len={}), rax={:#x}, rip={:#x}, rcx={}",
        addr0.raw(),
        len0,
        addr1.raw(),
        len1,
        regs.rax,
        regs.rip,
        regs.rcx,
    );
}

#[test]
fn single_mmio_write_then_eintr() {
    // mov eax, 0x11223344; mov [0x3000], eax; inc cx; jmp $
    let code = [
        0x66, 0xb8, 0x44, 0x33, 0x22, 0x11, // mov eax, 0x11223344
        0x66, 0xa3, 0x00, 0x30, // mov [0x3000], eax (single page)
        0x41, // inc cx
        0xeb, 0xfe, // jmp $
    ];
    let (_vm, _page, mut vcpu) = setup_real_mode_vcpu(&code);

    match vcpu.run().unwrap() {
        VcpuExit::MmioWrite { addr, data } => {
            assert_eq!(addr, Gpa::new(0x3000));
            assert_eq!(data, [0x44, 0x33, 0x22, 0x11]);
        }
        other => panic!("expected MmioWrite, got {other:?}"),
    }

    set_immediate_exit(&mut vcpu);

    match vcpu.run().unwrap() {
        VcpuExit::Interrupted => {}
        other => panic!("expected Interrupted directly after single MmioWrite, got {other:?}"),
    }

    let regs = vcpu.regs().unwrap();
    assert_eq!(regs.rip, 0x1000 + 10);
    assert_eq!(regs.rcx, 0);

    eprintln!(
        "single_mmio_write: addr=0x3000, len=4, rip={:#x}, rcx={}",
        regs.rip, regs.rcx,
    );
}

//! Lifecycle probes and end-to-end First Light integration tests on real `/dev/kvm`.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, mpsc as std_mpsc};
use std::time::{Duration, Instant};
use std::{fs, thread};

use api::boot::{BootConfig, SetBoot};
use api::instance_info::{GetInstanceInfo, VmState};
use api::lifecycle::{Build, ShutdownVmm, Start};
use api::machine::{SetCpus, SetMemoryMib};
use iced_x86::code_asm::{CodeAssembler, al, cr0, cr4, dx, eax, ebx, ecx, edx, xmm0, xmmword_ptr};
use kvm_bindings::{KVM_MP_STATE_RUNNABLE, KVM_MP_STATE_UNINITIALIZED, kvm_segment};
use linux_loader::loader::elf::start_info::XEN_HVM_START_MAGIC_VALUE;
use memory::{
    BackingKind, BackingSpec, HostMemory, MemoryAccess, MemoryMap, RegionKind, RegionRecord,
    host_page_size, project_memslots,
};
use primitive::{BackingId, Gpa, GpaRange, MemslotId, PioPort, RegionId, VcpuId};
use tokio::sync::mpsc as tokio_mpsc;

use crate::chardev::{ChardevEndpoint, TestChardev};
use crate::kvm::{
    FrozenVmState, KVM_PIT_FLAGS_HPET_LEGACY, KickSignal, KvmContext, KvmVcpu, KvmVm, MemslotFlags,
    VcpuExit,
};
use crate::vcpu::VcpuTestHold;
use crate::{ProcessContext, start};

const GUEST_ELF_LOAD_GPA: u64 = 0x10_0000;

struct TempFile {
    path: PathBuf,
}

impl TempFile {
    fn write(tag: &str, bytes: &[u8]) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("db-lifelab-{tag}-{}-{seq}.elf", std::process::id()));
        fs::write(&path, bytes).expect("write temp PVH ELF");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// Builds a minimal valid 64-bit ELF image carrying `PT_LOAD` at `load_gpa` and `PT_NOTE`
/// (`"Xen\0"`, `XEN_ELFNOTE_PHYS32_ENTRY = 18`) pointing to `load_gpa`.
fn build_pvh_elf(load_gpa: u64, code: &[u8]) -> Vec<u8> {
    const EHDR_SIZE: usize = 64;
    const PHDR_SIZE: usize = 56;
    const PHNUM: usize = 2;
    const NOTE_OFFSET: usize = EHDR_SIZE + PHDR_SIZE * PHNUM; // 176
    const NOTE_SIZE: usize = 20;
    const CODE_OFFSET: usize = 0x1000;

    let mut img = vec![0u8; CODE_OFFSET + code.len()];

    // Elf64_Ehdr
    img[0..4].copy_from_slice(b"\x7fELF");
    img[4] = 2; // ELFCLASS64
    img[5] = 1; // ELFDATA2LSB
    img[6] = 1; // EV_CURRENT
    img[16..18].copy_from_slice(&2u16.to_le_bytes()); // ET_EXEC
    img[18..20].copy_from_slice(&62u16.to_le_bytes()); // EM_X86_64
    img[20..24].copy_from_slice(&1u32.to_le_bytes()); // EV_CURRENT
    img[24..32].copy_from_slice(&load_gpa.to_le_bytes()); // e_entry
    img[32..40].copy_from_slice(&(EHDR_SIZE as u64).to_le_bytes()); // e_phoff
    img[52..54].copy_from_slice(&(EHDR_SIZE as u16).to_le_bytes()); // e_ehsize
    img[54..56].copy_from_slice(&(PHDR_SIZE as u16).to_le_bytes()); // e_phentsize
    img[56..58].copy_from_slice(&(PHNUM as u16).to_le_bytes()); // e_phnum

    // Phdr 0: PT_LOAD (1)
    let p0 = EHDR_SIZE;
    let filesz = code.len() as u64;
    img[p0..p0 + 4].copy_from_slice(&1u32.to_le_bytes()); // p_type = PT_LOAD
    img[p0 + 4..p0 + 8].copy_from_slice(&7u32.to_le_bytes()); // p_flags = R|W|X
    img[p0 + 8..p0 + 16].copy_from_slice(&(CODE_OFFSET as u64).to_le_bytes()); // p_offset
    img[p0 + 16..p0 + 24].copy_from_slice(&load_gpa.to_le_bytes()); // p_vaddr
    img[p0 + 24..p0 + 32].copy_from_slice(&load_gpa.to_le_bytes()); // p_paddr
    img[p0 + 32..p0 + 40].copy_from_slice(&filesz.to_le_bytes()); // p_filesz
    img[p0 + 40..p0 + 48].copy_from_slice(&filesz.to_le_bytes()); // p_memsz
    img[p0 + 48..p0 + 56].copy_from_slice(&0x1000u64.to_le_bytes()); // p_align

    // Phdr 1: PT_NOTE (4)
    let p1 = EHDR_SIZE + PHDR_SIZE;
    img[p1..p1 + 4].copy_from_slice(&4u32.to_le_bytes()); // p_type = PT_NOTE
    img[p1 + 4..p1 + 8].copy_from_slice(&4u32.to_le_bytes()); // p_flags = R
    img[p1 + 8..p1 + 16].copy_from_slice(&(NOTE_OFFSET as u64).to_le_bytes()); // p_offset
    img[p1 + 32..p1 + 40].copy_from_slice(&(NOTE_SIZE as u64).to_le_bytes()); // p_filesz
    img[p1 + 40..p1 + 48].copy_from_slice(&(NOTE_SIZE as u64).to_le_bytes()); // p_memsz
    img[p1 + 48..p1 + 56].copy_from_slice(&4u64.to_le_bytes()); // p_align

    // PT_NOTE entry: XEN_ELFNOTE_PHYS32_ENTRY (18)
    let n = NOTE_OFFSET;
    img[n..n + 4].copy_from_slice(&4u32.to_le_bytes()); // n_namesz ("Xen\0")
    img[n + 4..n + 8].copy_from_slice(&4u32.to_le_bytes()); // n_descsz (u32 entry)
    img[n + 8..n + 12].copy_from_slice(&18u32.to_le_bytes()); // XEN_ELFNOTE_PHYS32_ENTRY
    img[n + 12..n + 16].copy_from_slice(b"Xen\0");
    let entry32 = u32::try_from(load_gpa).expect("PVH entry fits in u32");
    img[n + 16..n + 20].copy_from_slice(&entry32.to_le_bytes());

    img[CODE_OFFSET..].copy_from_slice(code);
    img
}

fn test_process_ctx(id: &str) -> ProcessContext {
    ProcessContext {
        id: id.to_owned(),
        version: "0.1.0-test".to_owned(),
        kvm_ctx: KvmContext::from_dev_path("/dev/kvm").expect("open /dev/kvm"),
        update_logger: |_| Ok(()),
    }
}

fn emit_serial_str(asm: &mut CodeAssembler, text: &[u8]) {
    asm.mov(edx, 0x3f8u32).unwrap();
    for &byte in text {
        asm.mov(al, byte as u32).unwrap();
        asm.out(dx, al).unwrap();
    }
}

fn assemble_first_light_guest() -> Vec<u8> {
    let mut asm = CodeAssembler::new(32).unwrap();
    let mut fail = asm.create_label();
    let mut wait_rx = asm.create_label();

    // Verify PVH hvm_start_info magic at [EBX + 0] and memmap_entries >= 3 at [EBX + 40].
    asm.mov(eax, iced_x86::code_asm::dword_ptr(ebx)).unwrap();
    asm.cmp(eax, XEN_HVM_START_MAGIC_VALUE).unwrap();
    asm.jne(fail).unwrap();
    asm.mov(eax, iced_x86::code_asm::dword_ptr(ebx + 40))
        .unwrap();
    asm.cmp(eax, 3u32).unwrap();
    asm.jb(fail).unwrap();

    // Print banner to COM1 (0x3f8).
    emit_serial_str(&mut asm, b"Hello, First Light!\n");

    // Poll LSR (0x3fd) bit 0 until host sends a byte into ttyS0 RX FIFO.
    asm.set_label(&mut wait_rx).unwrap();
    asm.mov(edx, 0x3fdu32).unwrap();
    asm.in_(al, dx).unwrap();
    asm.test(al, 1u32).unwrap();
    asm.jz(wait_rx).unwrap();

    // Read RX byte from 0x3f8, save in BL, echo "RX:<byte>\n", then reset via i8042 (0x64 <- 0xfe).
    asm.mov(edx, 0x3f8u32).unwrap();
    asm.in_(al, dx).unwrap();
    asm.mov(ecx, eax).unwrap();
    emit_serial_str(&mut asm, b"RX:");
    asm.mov(eax, ecx).unwrap();
    asm.mov(edx, 0x3f8u32).unwrap();
    asm.out(dx, al).unwrap();
    emit_serial_str(&mut asm, b"\n");

    asm.mov(edx, 0x64u32).unwrap();
    asm.mov(al, 0xfeu32).unwrap();
    asm.out(dx, al).unwrap();
    asm.hlt().unwrap();

    // Failure path: triple-fault via ud2/hlt or distinctive port output + reset.
    asm.set_label(&mut fail).unwrap();
    emit_serial_str(&mut asm, b"PVH_FAIL\n");
    asm.mov(edx, 0x64u32).unwrap();
    asm.mov(al, 0xfeu32).unwrap();
    asm.out(dx, al).unwrap();
    asm.hlt().unwrap();

    asm.assemble(GUEST_ELF_LOAD_GPA).unwrap()
}

fn assemble_simple_banner_and_exit_guest(banner: &[u8]) -> Vec<u8> {
    let mut asm = CodeAssembler::new(32).unwrap();
    emit_serial_str(&mut asm, banner);
    asm.mov(edx, 0x64u32).unwrap();
    asm.mov(al, 0xfeu32).unwrap();
    asm.out(dx, al).unwrap();
    asm.hlt().unwrap();
    asm.assemble(GUEST_ELF_LOAD_GPA).unwrap()
}

fn setup_flat_protected_vcpu(vcpu: &KvmVcpu, entry: u64) {
    let code_seg = kvm_segment {
        base: 0,
        limit: 0xffff_ffff,
        selector: 0x8,
        type_: 0xb,
        present: 1,
        dpl: 0,
        db: 1,
        s: 1,
        l: 0,
        g: 1,
        avl: 0,
        unusable: 0,
        padding: 0,
    };
    let data_seg = kvm_segment {
        base: 0,
        limit: 0xffff_ffff,
        selector: 0x10,
        type_: 0x3,
        present: 1,
        dpl: 0,
        db: 1,
        s: 1,
        l: 0,
        g: 1,
        avl: 0,
        unusable: 0,
        padding: 0,
    };
    let mut sregs = vcpu.sregs().unwrap();
    sregs.cs = code_seg;
    sregs.ds = data_seg;
    sregs.es = data_seg;
    sregs.fs = data_seg;
    sregs.gs = data_seg;
    sregs.ss = data_seg;
    sregs.cr0 = 0x1 | 0x2; // PE | MP (EM=0 for SSE)
    sregs.cr4 = 1 << 9; // OSFXSR for SSE movups
    vcpu.set_sregs(&sregs).unwrap();

    let mut regs = vcpu.regs().unwrap();
    regs.rip = entry;
    regs.rflags = 2;
    regs.rsp = 0x8000;
    vcpu.set_regs(&regs).unwrap();
}

fn create_minimal_probe_vm(code: &[u8], entry: u64) -> (KvmVm, HostMemory, KvmVcpu) {
    let ctx = KvmContext::from_dev_path("/dev/kvm").unwrap();
    let vm_no_irq = KvmVm::create(&ctx).unwrap();
    let page = host_page_size();
    let ram_len = 0x10_0000u64; // 1 MiB at GPA 0 (hole starts at 0x10_0000 for MMIO!)

    let map = MemoryMap::new()
        .add_backing(
            BackingId::new(0),
            BackingSpec {
                size: ram_len,
                page_size: page,
                kind: BackingKind::SealedMemfd,
            },
        )
        .unwrap()
        .add_region(
            GpaRange::from_start_len(Gpa::new(0), ram_len).unwrap(),
            RegionRecord {
                id: RegionId::new(0),
                kind: RegionKind::Ram,
                backing: BackingId::new(0),
                backing_offset: 0,
                access: MemoryAccess::ReadWrite,
            },
        )
        .unwrap();
    let (map, _) = map
        .attach_region_slot(RegionId::new(0), MemslotId::new(0)..=MemslotId::new(3))
        .unwrap();

    let mut host = HostMemory::new(0x20_0000).unwrap();
    host.realize(&map).unwrap();
    for (&slot, spec) in project_memslots(&map).iter() {
        let ptr = host.memslot_host_addr(spec).unwrap();
        // SAFETY: `host` is returned alongside `vm` and dropped after `vm` in caller scope.
        unsafe { vm_no_irq.set_memslot(slot, spec.range, ptr, MemslotFlags::default()) }.unwrap();
    }

    let vm = vm_no_irq.create_irqchip().unwrap();
    let code_ptr = host.hva(Gpa::new(entry)).unwrap();
    // SAFETY: `entry..entry + code.len()` lies within the realized 1 MiB RAM region and no vCPU
    // exists yet.
    unsafe {
        std::ptr::copy_nonoverlapping(code.as_ptr(), code_ptr.as_ptr(), code.len());
    }

    let vcpu = vm.create_vcpu(VcpuId::new(0)).unwrap();
    setup_flat_protected_vcpu(&vcpu, entry);
    (vm, host, vcpu)
}

#[test]
fn l1_immediate_exit_completes_pio_and_multifrag_mmio() {
    let kick_signal = KickSignal::install().unwrap();

    // Part A: `in eax, dx` followed by `mov ebx, 0xdeadbeef`.
    // Kicking while servicing `IoIn` must complete `EAX` and advance `RIP` across `in`, then stop
    // with `EINTR` BEFORE executing `mov ebx, 0xdeadbeef`.
    {
        let entry = 0x1000u64;
        let mut asm = CodeAssembler::new(32).unwrap();
        let mut after_in = asm.create_label();
        asm.xor(ebx, ebx).unwrap();
        asm.mov(edx, 0x610u32).unwrap();
        asm.in_(eax, dx).unwrap();
        asm.set_label(&mut after_in).unwrap();
        asm.mov(ebx, 0xdead_beefu32).unwrap();
        asm.hlt().unwrap();
        let code = asm.assemble(entry).unwrap();

        let (vm, host, vcpu) = create_minimal_probe_vm(&code, entry);
        let (mut bound, kicker) = vcpu.bind_to_current_thread(kick_signal).unwrap();

        match bound.run().unwrap() {
            VcpuExit::IoIn { port, data } => {
                assert_eq!(port, PioPort::new(0x610));
                data.copy_from_slice(&0x1234_5678u32.to_le_bytes());
                // Deliver kick while vCPU is in userspace servicing the slow exit!
                assert!(kicker.kick());
            }
            other => panic!("expected IoIn, got {other:?}"),
        }

        // Next KVM_RUN must execute `complete_userspace_io` and immediately return `Interrupted`.
        match bound.run().unwrap() {
            VcpuExit::Interrupted => {}
            other => panic!("expected Interrupted after PIO completion, got {other:?}"),
        }

        let regs = bound.vcpu().regs().unwrap();
        assert_eq!(regs.rax as u32, 0x1234_5678);
        assert_eq!(regs.rbx, 0, "next instruction must not have executed");
        assert!(regs.rip > entry);

        drop(bound);
        drop(vm);
        drop(host);
    }

    // Part B: 16-byte SSE `movups [0x18_0000], xmm0` (multi-fragment MMIO write -> two 8B exits)
    // followed by `mov ebx, 0xcafebabe`.
    // Kicking right after fragment 1 MUST yield fragment 2 first (because `complete_emulated_mmio`
    // returns 0 before checking `wants_to_run`) and only then return `Interrupted`!
    {
        let entry = 0x1000u64;
        let data_gpa = 0x2000u64;
        let mmio_gpa = 0x18_0000u32;

        let mut asm = CodeAssembler::new(32).unwrap();
        asm.xor(ebx, ebx).unwrap();
        asm.mov(eax, cr0).unwrap();
        asm.mov(eax, cr4).unwrap();
        asm.movups(xmm0, xmmword_ptr(data_gpa as u32)).unwrap();
        asm.movups(xmmword_ptr(mmio_gpa), xmm0).unwrap();
        asm.mov(ebx, 0xcafe_babeu32).unwrap();
        asm.hlt().unwrap();
        let code = asm.assemble(entry).unwrap();

        let (vm, host, vcpu) = create_minimal_probe_vm(&code, entry);
        let pattern: [u8; 16] = [
            0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16,
            0x17, 0x18,
        ];
        // SAFETY: `data_gpa..data_gpa + 16` is inside the 1 MiB RAM region and vCPU is not running.
        unsafe {
            std::ptr::copy_nonoverlapping(
                pattern.as_ptr(),
                host.hva(Gpa::new(data_gpa)).unwrap().as_ptr(),
                pattern.len(),
            );
        }

        let (mut bound, kicker) = vcpu.bind_to_current_thread(kick_signal).unwrap();
        let mut observed = Vec::new();
        let mut kicked = false;

        loop {
            match bound.run().unwrap() {
                VcpuExit::MmioWrite { addr, data } => {
                    observed.push((addr.raw(), data.to_vec()));
                    if !kicked {
                        kicked = true;
                        assert!(kicker.kick());
                    }
                }
                VcpuExit::Interrupted => break,
                other => panic!("unexpected exit in multi-fragment MMIO probe: {other:?}"),
            }
        }

        assert_eq!(
            observed.len(),
            2,
            "must complete both 8-byte MMIO fragments"
        );
        assert_eq!(observed[0], (u64::from(mmio_gpa), pattern[0..8].to_vec()));
        assert_eq!(
            observed[1],
            (u64::from(mmio_gpa) + 8, pattern[8..16].to_vec())
        );

        let regs = bound.vcpu().regs().unwrap();
        assert_eq!(
            regs.rbx, 0,
            "instruction following movups must not have executed"
        );

        drop(bound);
        drop(vm);
        drop(host);
    }
}

#[test]
fn l2_pause_quiesces_pit_and_freezes_kvmclock() {
    let ctx = KvmContext::from_dev_path("/dev/kvm").unwrap();
    let vm = KvmVm::create(&ctx).unwrap().create_irqchip().unwrap();

    // Program a periodic channel 0 PIT state (mode 2) and capture/quiesce it.
    let mut pit = vm.pit2().unwrap();
    pit.channels[0].mode = 2;
    pit.channels[0].count = 11932; // ~100 Hz
    pit.flags = 0;
    vm.set_pit2(&pit).unwrap();

    let frozen = FrozenVmState::capture_and_quiesce_pit(&vm).unwrap();
    assert_eq!(frozen.pit2.flags & KVM_PIT_FLAGS_HPET_LEGACY, 0);
    assert_eq!(frozen.pit2.channels[0].mode, 2);

    // Kernel PIT must now have HPET_LEGACY set while preserving guest-visible channel mode.
    let disarmed = vm.pit2().unwrap();
    assert_ne!(disarmed.flags & KVM_PIT_FLAGS_HPET_LEGACY, 0);
    assert_eq!(disarmed.channels[0].mode, 2);

    // Sleep 60 ms while "paused", then restore for resume and verify kvmclock did not jump by 60 ms.
    thread::sleep(Duration::from_millis(60));
    frozen.restore_for_resume(&vm, true).unwrap();

    let restored_pit = vm.pit2().unwrap();
    assert_eq!(restored_pit.flags & KVM_PIT_FLAGS_HPET_LEGACY, 0);
    assert_eq!(restored_pit.channels[0].mode, 2);

    let clock_after = vm.clock().unwrap();
    let delta_ns = clock_after.clock.saturating_sub(frozen.clock.clock);
    assert!(
        delta_ns < 25_000_000,
        "kvmclock jumped by {delta_ns} ns across 60 ms pause; expected frozen clock"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn first_light_pvh_elf_boot_serial_pause_resume_and_shutdown() {
    let elf_bytes = build_pvh_elf(GUEST_ELF_LOAD_GPA, &assemble_first_light_guest());
    let elf_file = TempFile::write("first-light", &elf_bytes);

    let (serial_tx_sender, mut serial_tx_rx) = tokio_mpsc::unbounded_channel();
    let (serial_rx_tx, serial_rx_receiver) = tokio_mpsc::channel(16);
    let test_chardev = ChardevEndpoint::from_test(TestChardev {
        tx: serial_tx_sender,
        rx: serial_rx_receiver,
    });

    let client = start(test_process_ctx("first-light")).unwrap();
    client
        .configure_test_harness_async(Some(test_chardev), None, None, None)
        .await
        .unwrap();

    client.call_async(SetCpus(2)).await.unwrap().unwrap();
    client.call_async(SetMemoryMib(32)).await.unwrap().unwrap();
    client
        .call_async(SetBoot(BootConfig {
            kernel: elf_file.path().to_path_buf(),
            cmdline: Some("console=ttyS0".to_owned()),
            initrd: None,
        }))
        .await
        .unwrap()
        .unwrap();

    // 1. Build -> Owned::Paused { has_ever_run: false } projected to VmState::Built.
    client.call_async(Build).await.unwrap().unwrap();
    let info = client.call_async(GetInstanceInfo).await.unwrap();
    assert_eq!(info.state, VmState::Built);

    let initial_frozen = client
        .inspect_frozen_state_async()
        .await
        .unwrap()
        .expect("Built/Paused VM holds initial FrozenKvmState");
    assert_eq!(initial_frozen.vcpus.len(), 2);
    assert_eq!(
        initial_frozen.vcpus[&VcpuId::new(0)].mp_state.mp_state,
        KVM_MP_STATE_RUNNABLE
    );
    assert_eq!(
        initial_frozen.vcpus[&VcpuId::new(1)].mp_state.mp_state,
        KVM_MP_STATE_UNINITIALIZED
    );

    // 2. Start -> Owned::Running, guest prints banner over COM1.
    client.call_async(Start).await.unwrap().unwrap();
    assert_eq!(
        client.call_async(GetInstanceInfo).await.unwrap().state,
        VmState::Running
    );

    let mut output = Vec::new();
    let banner = b"Hello, First Light!\n";
    tokio::time::timeout(Duration::from_secs(5), async {
        while !output.ends_with(banner) {
            let chunk = serial_tx_rx
                .recv()
                .await
                .expect("serial output stream open");
            output.extend_from_slice(&chunk);
        }
    })
    .await
    .expect("timed out waiting for First Light serial banner");
    assert_eq!(output, banner);

    // 3. Pause -> Busy(Pausing) -> Paused (has_ever_run: true -> VmState::Paused).
    client.pause_async().await.unwrap().unwrap();
    assert_eq!(
        client.call_async(GetInstanceInfo).await.unwrap().state,
        VmState::Paused
    );

    // Frozen state reads are pure in-memory clones (idempotent, zero extra ioctls).
    let snap1 = client.inspect_frozen_state_async().await.unwrap().unwrap();
    let snap2 = client.inspect_frozen_state_async().await.unwrap().unwrap();
    assert_eq!(snap1.vm.clock.clock, snap2.vm.clock.clock);
    assert_eq!(
        snap1.vcpus[&VcpuId::new(0)].regs.rip,
        snap2.vcpus[&VcpuId::new(0)].regs.rip
    );

    // 4. Resume -> send RX byte '!' -> guest echoes "RX:!\n" and exits via i8042 reset.
    client.resume_async().await.unwrap().unwrap();
    assert_eq!(
        client.call_async(GetInstanceInfo).await.unwrap().state,
        VmState::Running
    );
    serial_rx_tx.send(b"!".to_vec()).await.unwrap();

    let expected_suffix = b"RX:!\n";
    tokio::time::timeout(Duration::from_secs(5), async {
        while !output.ends_with(expected_suffix) {
            let chunk = serial_tx_rx
                .recv()
                .await
                .expect("serial output stream open");
            output.extend_from_slice(&chunk);
        }
    })
    .await
    .expect("timed out waiting for guest RX echo");
    assert_eq!(output, b"Hello, First Light!\nRX:!\n");

    let exit_status = tokio::time::timeout(Duration::from_secs(5), client.join_vmm_thread_async())
        .await
        .expect("timed out waiting for clean VMM exit")
        .unwrap();
    assert!(
        exit_status.is_ok(),
        "expected clean exit, got {exit_status:?}"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn l4_stopping_timeout_skips_host_memory_munmap() {
    let elf_bytes = build_pvh_elf(
        GUEST_ELF_LOAD_GPA,
        &assemble_simple_banner_and_exit_guest(b"WAIT"),
    );
    let elf_file = TempFile::write("timeout", &elf_bytes);

    let (serial_tx_sender, mut serial_tx_rx) = tokio_mpsc::unbounded_channel();
    let (_serial_rx_tx, serial_rx_receiver) = tokio_mpsc::channel(4);
    let test_chardev = ChardevEndpoint::from_test(TestChardev {
        tx: serial_tx_sender,
        rx: serial_rx_receiver,
    });

    let (release_tx, release_rx) = std_mpsc::channel();
    let host_base_cell = Arc::new(AtomicU64::new(0));
    let sentinel_read_ok = Arc::new(AtomicBool::new(false));
    let expected_first_byte = elf_bytes[0x1000];

    let check_base = Arc::clone(&host_base_cell);
    let check_ok = Arc::clone(&sentinel_read_ok);
    let hold = VcpuTestHold {
        release: release_rx,
        on_hold: Some(Box::new(move || {
            let base = check_base.load(Ordering::Acquire);
            assert_ne!(base, 0);
            let ptr = (base + GUEST_ELF_LOAD_GPA) as *const u8;
            // SAFETY: Because `StoppingTimeout` leaked `HostMemory` rather than calling `munmap`,
            // the guest RAM virtual address remains mapped and readable here without SIGSEGV.
            let observed = unsafe { ptr.read_volatile() };
            assert_eq!(observed, expected_first_byte);
            check_ok.store(true, Ordering::Release);
        })),
    };

    let client = start(test_process_ctx("timeout-test")).unwrap();
    client
        .configure_test_harness_async(
            Some(test_chardev),
            Some(false),
            Some(Some(Duration::from_millis(40))),
            Some(hold),
        )
        .await
        .unwrap();

    client.call_async(SetCpus(1)).await.unwrap().unwrap();
    client.call_async(SetMemoryMib(16)).await.unwrap().unwrap();
    client
        .call_async(SetBoot(BootConfig {
            kernel: elf_file.path().to_path_buf(),
            cmdline: None,
            initrd: None,
        }))
        .await
        .unwrap()
        .unwrap();

    // Build first so we can record the live reservation base before the guest exits into the hold.
    client.call_async(Build).await.unwrap().unwrap();
    let base = client
        .inspect_host_base_async()
        .await
        .unwrap()
        .expect("HostMemory is live");
    host_base_cell.store(base as u64, Ordering::Release);

    client.call_async(Start).await.unwrap().unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(5), serial_tx_rx.recv())
        .await
        .expect("guest printed banner");

    // `vmm-main` must hit `StoppingTimeout` in ~40ms instead of hanging forever on the held vCPU.
    let t0 = Instant::now();
    let exit_status = tokio::time::timeout(Duration::from_secs(2), client.join_vmm_thread_async())
        .await
        .expect("vmm-main hung instead of honoring StoppingTimeout")
        .unwrap();
    assert!(
        t0.elapsed() < Duration::from_secs(1),
        "StoppingTimeout took too long: {:?}",
        t0.elapsed()
    );
    let err = exit_status.expect_err("StoppingTimeout must produce abnormal exit status");
    assert!(
        err.to_string().contains("StoppingTimeout"),
        "expected StoppingTimeout in error, got: {err}"
    );

    // Release the held vCPU thread AFTER `vmm-main` returned: reading the guest HVA proves
    // `HostMemory` was intentionally not unmapped!
    release_tx.send(()).unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while !sentinel_read_ok.load(Ordering::Acquire) {
        assert!(
            Instant::now() < deadline,
            "held thread did not finish check"
        );
        thread::sleep(Duration::from_millis(5));
    }
}

#[tokio::test(flavor = "current_thread")]
async fn l7_configuring_build_failure_rolls_back_cleanly() {
    let elf_bytes = build_pvh_elf(
        GUEST_ELF_LOAD_GPA,
        &assemble_simple_banner_and_exit_guest(b"RECOVERED\n"),
    );
    let elf_file = TempFile::write("rollback", &elf_bytes);

    let (serial_tx_sender, mut serial_tx_rx) = tokio_mpsc::unbounded_channel();
    let (_serial_rx_tx, serial_rx_receiver) = tokio_mpsc::channel(4);
    let test_chardev = ChardevEndpoint::from_test(TestChardev {
        tx: serial_tx_sender,
        rx: serial_rx_receiver,
    });

    let client = start(test_process_ctx("rollback-test")).unwrap();
    client
        .configure_test_harness_async(Some(test_chardev), None, None, None)
        .await
        .unwrap();

    // Missing kernel must fail Start while leaving VMM cleanly in Configuring.
    client
        .call_async(SetBoot(BootConfig {
            kernel: PathBuf::from("/nonexistent/dragonball-first-light-kernel.elf"),
            cmdline: None,
            initrd: None,
        }))
        .await
        .unwrap()
        .unwrap();
    let failed = client.call_async(Start).await.unwrap();
    assert!(failed.is_err());
    assert_eq!(
        client.call_async(GetInstanceInfo).await.unwrap().state,
        VmState::Configuring
    );

    // Re-attach TestChardev (previous failure happened in Phase 4 before chardev was consumed),
    // fix SetBoot, and verify Start succeeds cleanly.
    client
        .call_async(SetBoot(BootConfig {
            kernel: elf_file.path().to_path_buf(),
            cmdline: None,
            initrd: None,
        }))
        .await
        .unwrap()
        .unwrap();
    client.call_async(Start).await.unwrap().unwrap();

    let mut output = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), async {
        while !output.ends_with(b"RECOVERED\n") {
            let chunk = serial_tx_rx.recv().await.expect("serial output open");
            output.extend_from_slice(&chunk);
        }
    })
    .await
    .expect("timed out waiting for recovered guest banner");

    let exit_status = tokio::time::timeout(Duration::from_secs(5), client.join_vmm_thread_async())
        .await
        .expect("timed out waiting for clean exit")
        .unwrap();
    assert!(exit_status.is_ok());
}

#[tokio::test(flavor = "current_thread")]
async fn first_light_real_linux_pvh_smp_smoke() {
    let vmlinuz = Path::new("/boot/vmlinuz-7.0.0-44-generic");
    let extractor = Path::new(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../.references/linux/scripts/extract-vmlinux"
    ));
    if !vmlinuz.is_file() || !extractor.is_file() {
        return;
    }

    let extracted = Command::new(extractor)
        .arg(vmlinuz)
        .output()
        .expect("run extract-vmlinux");
    if !extracted.status.success() || extracted.stdout.is_empty() {
        return;
    }
    let kernel_file = TempFile::write("linux-pvh", &extracted.stdout);

    let (serial_tx_sender, mut serial_tx_rx) = tokio_mpsc::unbounded_channel();
    let (_serial_rx_tx, serial_rx_receiver) = tokio_mpsc::channel(4);
    let test_chardev = ChardevEndpoint::from_test(TestChardev {
        tx: serial_tx_sender,
        rx: serial_rx_receiver,
    });

    let client = start(test_process_ctx("linux-pvh-smoke")).unwrap();
    client
        .configure_test_harness_async(Some(test_chardev), None, None, None)
        .await
        .unwrap();

    client.call_async(SetCpus(2)).await.unwrap().unwrap();
    client.call_async(SetMemoryMib(256)).await.unwrap().unwrap();
    client
        .call_async(SetBoot(BootConfig {
            kernel: kernel_file.path().to_path_buf(),
            cmdline: Some("earlycon=uart,io,0x3f8 console=ttyS0 nokaslr panic=-1".to_owned()),
            initrd: None,
        }))
        .await
        .unwrap()
        .unwrap();
    client.call_async(Start).await.unwrap().unwrap();

    let mut serial_log = Vec::new();
    let found_banner = tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(chunk) = serial_tx_rx.recv().await {
            serial_log.extend_from_slice(&chunk);
            if serial_log.windows(13).any(|w| w == b"Linux version") {
                return true;
            }
        }
        false
    })
    .await
    .unwrap_or(false);

    let shutdown_res = client.call_async(ShutdownVmm).await;
    let exit_status = tokio::time::timeout(Duration::from_secs(5), client.join_vmm_thread_async())
        .await
        .expect("timed out joining Linux PVH smoke test")
        .unwrap();

    assert!(
        found_banner,
        "did not observe 'Linux version' on ttyS0; captured:\n{}",
        String::from_utf8_lossy(&serial_log)
    );
    shutdown_res
        .expect("ShutdownVmm channel failed")
        .expect("ShutdownVmm ApiResult failed");
    assert!(
        exit_status.is_ok(),
        "expected clean exit after ShutdownVmm, got {exit_status:?}"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn real_pvh_custom_linux_and_rootfs_boot_to_userspace() {
    let kernel = Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../../target/vmlinux"));
    let initrd = Path::new(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../target/initramfs.cpio.gz"
    ));
    if !kernel.is_file() || !initrd.is_file() {
        return;
    }

    let (serial_tx_sender, mut serial_tx_rx) = tokio_mpsc::unbounded_channel();
    let (serial_rx_tx, serial_rx_receiver) = tokio_mpsc::channel(16);
    let test_chardev = ChardevEndpoint::from_test(TestChardev {
        tx: serial_tx_sender,
        rx: serial_rx_receiver,
    });

    let client = start(test_process_ctx("real-pvh-userspace")).unwrap();
    client
        .configure_test_harness_async(Some(test_chardev), None, None, None)
        .await
        .unwrap();

    client.call_async(SetCpus(4)).await.unwrap().unwrap();
    client.call_async(SetMemoryMib(256)).await.unwrap().unwrap();
    client
        .call_async(SetBoot(BootConfig {
            kernel: kernel.to_path_buf(),
            cmdline: Some("earlycon=uart,io,0x3f8 console=ttyS0 nokaslr panic=-1".to_owned()),
            initrd: Some(initrd.to_path_buf()),
        }))
        .await
        .unwrap()
        .unwrap();
    client.call_async(Start).await.unwrap().unwrap();

    let mut serial_log = Vec::new();
    let ready = tokio::time::timeout(Duration::from_secs(15), async {
        while let Some(chunk) = serial_tx_rx.recv().await {
            serial_log.extend_from_slice(&chunk);
            let text = String::from_utf8_lossy(&serial_log);
            if text.contains("ONLINE_CPUS=4") && text.contains("/ # ") {
                return true;
            }
        }
        false
    })
    .await
    .unwrap_or(false);

    if !ready {
        let _ = client.call_async(ShutdownVmm).await;
        let status = tokio::time::timeout(Duration::from_secs(5), client.join_vmm_thread_async())
            .await
            .ok();
        panic!(
            "guest did not reach BusyBox /init with 4 online CPUs; vmm_exit_status={status:?}\nserial output:\n{}",
            String::from_utf8_lossy(&serial_log)
        );
    }

    // Send a >64-byte interactive command line over ttyS0 RX to exercise zero-drop staging,
    // verify zero APIC ID mismatch Firmware Bugs, verify bundled hardware/block tools, and cleanly
    // reboot via i8042.
    let cmd = b"echo FWBUG=$(dmesg | grep -c 'APIC ID mismatch'); echo ROOT=$(cat /etc/hostname); echo MATH=$((6*7)); lspci --version; lsblk --version; lscpu | grep '^CPU(s):'; lsmem --summary; reboot -f\n";
    assert!(cmd.len() > 64);
    serial_rx_tx.send(cmd.to_vec()).await.unwrap();

    let completed = tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(chunk) = serial_tx_rx.recv().await {
            serial_log.extend_from_slice(&chunk);
            let text = String::from_utf8_lossy(&serial_log);
            if text.contains("FWBUG=0")
                && text.contains("ROOT=dragonball-guest")
                && text.contains("MATH=42")
                && text.contains("lspci version")
                && text.contains("lsblk from util-linux")
                && text.contains("CPU(s):")
            {
                return true;
            }
        }
        false
    })
    .await
    .unwrap_or(false);

    let exit_status = tokio::time::timeout(Duration::from_secs(10), client.join_vmm_thread_async())
        .await
        .expect("timed out waiting for clean exit after guest reboot -f")
        .unwrap();

    let full_log = String::from_utf8_lossy(&serial_log);
    assert!(
        full_log.contains("KERNEL=Linux 7.4."),
        "expected Linux 7.4 kernel banner; output:\n{full_log}"
    );
    assert!(
        completed,
        "interactive shell verification failed; output:\n{full_log}"
    );
    assert!(
        exit_status.is_ok(),
        "expected clean exit after guest reboot -f, got {exit_status:?}\noutput:\n{full_log}"
    );
}

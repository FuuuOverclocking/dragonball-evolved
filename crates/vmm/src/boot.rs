//! Strict ELF/PVH loading and x86 vCPU reset state for the baseline platform.
//!
//! Planning from image bytes is pure. File reads, guest writes, and KVM ioctls
//! are confined to `prepare`, `load`, and `configure_vcpu`, respectively.

use std::fs;
use std::num::NonZeroU64;
use std::ops::Range;

use anyhow::{Context, Result, anyhow, ensure};
use kvm_bindings::{
    CpuId, KVM_MAX_CPUID_ENTRIES, KVM_MP_STATE_RUNNABLE, KVM_MP_STATE_UNINITIALIZED, kvm_dtable,
    kvm_fpu, kvm_mp_state, kvm_regs, kvm_segment, kvm_sregs,
};
use kvm_ioctls::VcpuFd;
use vm_memory::{Bytes, GuestAddress, GuestMemoryBackend};

use crate::acpi::{AcpiTables, MAX_VCPUS, RSDP_ADDR};
use crate::memory::{
    AddressMap, E820Kind, GpaLedger, GpaRange, GrantRequest, MemoryLayout, MemoryView, Owner,
    Placement, e820, x86_64,
};

pub const DEFAULT_CMDLINE: &str = "console=hvc0";
pub const START_INFO_ADDR: u64 = 0x1_0000;
pub const GDT_ADDR: u64 = START_INFO_ADDR + 0x80;
pub const IDT_ADDR: u64 = START_INFO_ADDR + 0xa0;
const CMDLINE_ADDR: u64 = 0x2000;
const CMDLINE_LIMIT: usize = 2048;
const MEMMAP_OFFSET: usize = 0x100;
const START_MAGIC: u32 = 0x336e_c578;
const FOUR_GIB: u64 = 1 << 32;

#[derive(Debug)]
struct LoadSegment {
    address: u64,
    memory_size: u64,
    file: Range<usize>,
}

#[derive(Debug)]
struct ElfImage {
    segments: Vec<LoadSegment>,
    entry: u64,
}

struct Payload {
    address: u64,
    bytes: Vec<u8>,
}

/// Owns the exact input bytes and the allocation record. Loading never reads
/// paths or reruns placement policy. Snapshots persist the ledger and loaded
/// guest memory; restore replays that record instead of preparing a new plan.
pub struct BootPlan {
    kernel: Vec<u8>,
    segments: Vec<LoadSegment>,
    payloads: Vec<Payload>,
    ledger: GpaLedger,
    entry: u64,
}

impl BootPlan {
    pub fn prepare(
        boot: &api::boot::BootConfig,
        vcpus: u32,
        map: &AddressMap,
        layout: &MemoryLayout,
    ) -> Result<Self> {
        let kernel = fs::read(&boot.kernel)
            .with_context(|| format!("read PVH ELF kernel {}", boot.kernel.display()))?;
        let initrd = boot
            .initrd
            .as_ref()
            .map(|path| fs::read(path).with_context(|| format!("read initrd {}", path.display())))
            .transpose()?;
        Self::from_images(kernel, boot.cmdline.as_deref(), initrd, vcpus, map, layout)
    }

    fn from_images(
        kernel: Vec<u8>,
        cmdline: Option<&str>,
        initrd: Option<Vec<u8>>,
        vcpus: u32,
        map: &AddressMap,
        layout: &MemoryLayout,
    ) -> Result<Self> {
        ensure!(
            (1..=MAX_VCPUS).contains(&vcpus),
            "unsupported vCPU count {vcpus}"
        );
        let elf = parse_elf(&kernel)?;
        let cmdline = command_line(cmdline)?;
        if let Some(bytes) = &initrd {
            ensure!(!bytes.is_empty(), "empty initrd");
        }
        let acpi = AcpiTables::build(vcpus, map)?;
        let mut ledger = GpaLedger::default();
        allocate(
            &mut ledger,
            map,
            Owner::LegacyHole,
            0x10_0000 - x86_64::LEGACY_HOLE_START,
            Placement::Fixed(GuestAddress(x86_64::LEGACY_HOLE_START)),
        )?;
        for segment in &elf.segments {
            allocate(
                &mut ledger,
                map,
                Owner::Kernel,
                segment.memory_size,
                Placement::Fixed(GuestAddress(segment.address)),
            )?;
        }
        allocate(
            &mut ledger,
            map,
            Owner::AcpiTables,
            acpi.bytes.len() as u64,
            Placement::Fixed(GuestAddress(RSDP_ADDR)),
        )?;
        let cmdline_address = allocate(
            &mut ledger,
            map,
            Owner::Cmdline,
            cmdline.len() as u64,
            Placement::Fixed(GuestAddress(CMDLINE_ADDR)),
        )?;
        let mut payloads = vec![
            Payload {
                address: RSDP_ADDR,
                bytes: acpi.bytes,
            },
            Payload {
                address: cmdline_address,
                bytes: cmdline,
            },
        ];
        // Only LegacyHole and AcpiTables split E820. Kernel, bootinfo, command
        // line, and initrd are RAM that Linux itself reserves during early boot.
        let memory_map = e820(layout, &ledger);
        ensure!(!memory_map.is_empty(), "empty PVH memory map");
        let bootinfo_size = MEMMAP_OFFSET
            .checked_add(
                memory_map
                    .len()
                    .checked_mul(24)
                    .context("PVH memory map size overflow")?,
            )
            .context("PVH bootinfo size overflow")?;
        ensure!(
            bootinfo_size <= (RSDP_ADDR - START_INFO_ADDR) as usize,
            "PVH bootinfo overlaps ACPI"
        );
        allocate(
            &mut ledger,
            map,
            Owner::BootInfo,
            bootinfo_size as u64,
            Placement::Fixed(GuestAddress(START_INFO_ADDR)),
        )?;
        let module = if let Some(bytes) = initrd {
            let size = bytes.len() as u64;
            let address = allocate(
                &mut ledger,
                map,
                Owner::Initrd,
                size,
                Placement::Anywhere {
                    align: 4096,
                    top_down: true,
                },
            )?;
            payloads.push(Payload { address, bytes });
            Some((address, size))
        } else {
            None
        };
        let bootinfo = start_info_bytes(cmdline_address, module, &memory_map)?;
        payloads.push(Payload {
            address: START_INFO_ADDR,
            bytes: bootinfo,
        });
        let regions: Vec<_> = layout.regions().map(|region| region.range).collect();
        for grant in ledger.grants() {
            ensure!(
                covered(&regions, grant.range.start().0, grant.range.len().get()),
                "unbacked boot allocation: {grant:?}"
            );
        }
        Ok(Self {
            kernel,
            segments: elf.segments,
            payloads,
            ledger,
            entry: elf.entry,
        })
    }

    pub fn ledger(&self) -> &GpaLedger {
        &self.ledger
    }

    /// The caller holds the pre-run memory capability. Check the whole plan
    /// against one stable view before the first write; zero every PT_LOAD BSS.
    pub fn load(&self, memory: &MemoryView) -> Result<()> {
        let guard = memory.memory();
        self.load_into(&*guard)
    }

    fn load_into(&self, memory: &impl GuestMemoryBackend) -> Result<()> {
        for segment in &self.segments {
            let size = usize::try_from(segment.memory_size).context("kernel segment too large")?;
            ensure!(
                memory.check_range(GuestAddress(segment.address), size),
                "kernel segment is not backed at {:#x}",
                segment.address
            );
        }
        for payload in &self.payloads {
            ensure!(
                memory.check_range(GuestAddress(payload.address), payload.bytes.len()),
                "boot payload is not backed at {:#x}",
                payload.address
            );
        }
        let zeros = [0u8; 4096];
        for segment in &self.segments {
            memory
                .write_slice(
                    &self.kernel[segment.file.clone()],
                    GuestAddress(segment.address),
                )
                .context("write ELF PT_LOAD")?;
            let mut address = segment.address + segment.file.len() as u64;
            let end = segment.address + segment.memory_size;
            while address < end {
                let count = (end - address).min(zeros.len() as u64) as usize;
                memory
                    .write_slice(&zeros[..count], GuestAddress(address))
                    .context("zero ELF BSS")?;
                address += count as u64;
            }
        }
        for payload in &self.payloads {
            memory
                .write_slice(&payload.bytes, GuestAddress(payload.address))
                .context("write PVH boot payload")?;
        }
        Ok(())
    }

    pub fn pvh_entry(&self) -> u64 {
        self.entry
    }

    pub fn start_info(&self) -> u64 {
        START_INFO_ADDR
    }
}

fn allocate(
    ledger: &mut GpaLedger,
    map: &AddressMap,
    owner: Owner,
    size: u64,
    placement: Placement,
) -> Result<u64> {
    let request = GrantRequest {
        owner,
        size: NonZeroU64::new(size).context("empty boot allocation")?,
        placement,
    };
    let (next, grant) = ledger
        .grant(map, &request)
        .map_err(|error| anyhow!("boot GPA allocation: {error:?}"))?;
    let address = grant.range.start().0;
    *ledger = next;
    Ok(address)
}

fn covered(regions: &[GpaRange], start: u64, size: u64) -> bool {
    let Some(end) = start.checked_add(size) else {
        return false;
    };
    let mut cursor = start;
    while cursor < end {
        let Some(region) = regions
            .iter()
            .find(|region| region.start().0 <= cursor && cursor < region.end().0)
        else {
            return false;
        };
        cursor = region.end().0.min(end);
    }
    true
}

fn command_line(cmdline: Option<&str>) -> Result<Vec<u8>> {
    let cmdline = cmdline.unwrap_or(DEFAULT_CMDLINE);
    ensure!(
        cmdline.is_ascii() && !cmdline.as_bytes().contains(&0),
        "PVH command line must be ASCII without embedded NUL"
    );
    ensure!(
        cmdline.len() < CMDLINE_LIMIT,
        "kernel command line exceeds {} bytes",
        CMDLINE_LIMIT - 1
    );
    let mut bytes = cmdline.as_bytes().to_vec();
    bytes.push(0);
    Ok(bytes)
}

fn start_info_bytes(
    cmdline: u64,
    module: Option<(u64, u64)>,
    memory_map: &[(GpaRange, E820Kind)],
) -> Result<Vec<u8>> {
    let entries = u32::try_from(memory_map.len()).context("too many PVH memory map entries")?;
    let length = MEMMAP_OFFSET
        .checked_add(
            memory_map
                .len()
                .checked_mul(24)
                .context("PVH memory map size overflow")?,
        )
        .context("PVH bootinfo size overflow")?;
    let mut bytes = vec![0; length];
    put32(&mut bytes, 0, START_MAGIC);
    put32(&mut bytes, 4, 1);
    put64(&mut bytes, 24, cmdline);
    put64(&mut bytes, 32, RSDP_ADDR);
    put64(&mut bytes, 40, START_INFO_ADDR + MEMMAP_OFFSET as u64);
    put32(&mut bytes, 48, entries);
    if let Some((address, size)) = module {
        put32(&mut bytes, 12, 1);
        put64(&mut bytes, 16, START_INFO_ADDR + 56);
        put64(&mut bytes, 56, address);
        put64(&mut bytes, 64, size);
    }
    // Flat 32-bit segments and a busy 32-bit TSS, as required by the PVH ABI.
    // The OS installs its own stack/GDT/IDT. No boot page tables are needed.
    for (index, descriptor) in [
        0,
        0x00cf_9b00_0000_ffff,
        0x00cf_9300_0000_ffff,
        0x0000_8b00_0000_0067,
    ]
    .into_iter()
    .enumerate()
    {
        put64(
            &mut bytes,
            (GDT_ADDR - START_INFO_ADDR) as usize + index * 8,
            descriptor,
        );
    }
    for (index, (range, kind)) in memory_map.iter().enumerate() {
        let at = MEMMAP_OFFSET + index * 24;
        put64(&mut bytes, at, range.start().0);
        put64(&mut bytes, at + 8, range.len().get());
        put32(
            &mut bytes,
            at + 16,
            match kind {
                E820Kind::Ram => 1,
                E820Kind::Reserved => 2,
                E820Kind::Acpi => 3,
            },
        );
    }
    Ok(bytes)
}

fn put32(bytes: &mut [u8], at: usize, value: u32) {
    bytes[at..at + 4].copy_from_slice(&value.to_le_bytes());
}

fn put64(bytes: &mut [u8], at: usize, value: u64) {
    bytes[at..at + 8].copy_from_slice(&value.to_le_bytes());
}

fn file_range(image: &[u8], offset: u64, length: u64) -> Result<Range<usize>> {
    let end = offset
        .checked_add(length)
        .context("ELF file range overflow")?;
    ensure!(end <= image.len() as u64, "truncated ELF file range");
    Ok(usize::try_from(offset)?..usize::try_from(end)?)
}

fn u16_at(bytes: &[u8], at: usize) -> u16 {
    u16::from_le_bytes(bytes[at..at + 2].try_into().expect("validated ELF record"))
}

fn u32_at(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(bytes[at..at + 4].try_into().expect("validated ELF record"))
}

fn u64_at(bytes: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(bytes[at..at + 8].try_into().expect("validated ELF record"))
}

fn parse_elf(image: &[u8]) -> Result<ElfImage> {
    ensure!(image.len() >= 64, "truncated ELF header");
    ensure!(
        &image[..4] == b"\x7fELF",
        "kernel is not ELF (PVH requires vmlinux, not bzImage)"
    );
    ensure!(
        image[4] == 2 && image[5] == 1 && image[6] == 1,
        "PVH requires little-endian ELF64 version 1"
    );
    ensure!(
        u16_at(image, 16) == 2 && u16_at(image, 18) == 62 && u32_at(image, 20) == 1,
        "PVH requires an executable x86-64 ELF"
    );
    ensure!(
        u16_at(image, 52) == 64 && u16_at(image, 54) == 56,
        "invalid ELF header/program header size"
    );
    let phnum = u16_at(image, 56) as u64;
    ensure!(
        phnum > 0 && phnum != 0xffff,
        "missing or extended ELF program header count"
    );
    let phoff = u64_at(image, 32);
    ensure!(phoff >= 64, "ELF program headers overlap ELF header");
    let headers = file_range(image, phoff, phnum * 56)?;
    let shoff = u64_at(image, 40);
    let shnum = u16_at(image, 60) as u64;
    let shstr = u16_at(image, 62) as u64;
    if shoff != 0 {
        ensure!(
            shoff >= 64 && shnum > 0 && u16_at(image, 58) == 64 && shstr < shnum,
            "invalid or unsupported extended ELF section table"
        );
        file_range(image, shoff, shnum * 64)?;
    } else {
        ensure!(shnum == 0 && shstr == 0, "missing ELF section table");
    }
    let mut segments = Vec::new();
    let mut entry = None;
    for ph in image[headers].as_chunks::<56>().0 {
        let kind = u32_at(ph, 0);
        if kind != 1 && kind != 4 {
            continue;
        }
        let offset = u64_at(ph, 8);
        let vaddr = u64_at(ph, 16);
        let paddr = u64_at(ph, 24);
        let filesz = u64_at(ph, 32);
        let memsz = u64_at(ph, 40);
        let align = u64_at(ph, 48);
        let file = file_range(image, offset, filesz)?;
        if kind == 4 {
            parse_notes(&image[file], &mut entry)?;
            continue;
        }
        ensure!(filesz <= memsz, "ELF PT_LOAD file size exceeds memory size");
        ensure!(
            align <= 1 || (align.is_power_of_two() && offset % align == vaddr % align),
            "invalid ELF PT_LOAD alignment"
        );
        vaddr
            .checked_add(memsz)
            .context("ELF virtual address overflow")?;
        let end = paddr
            .checked_add(memsz)
            .context("ELF physical address overflow")?;
        ensure!(
            paddr != 0 && end <= FOUR_GIB,
            "ELF PT_LOAD is outside the PVH 32-bit address space"
        );
        if memsz == 0 {
            continue;
        }
        segments.push(LoadSegment {
            address: paddr,
            memory_size: memsz,
            file,
        });
    }
    ensure!(!segments.is_empty(), "ELF has no loadable segments");
    segments.sort_by_key(|segment| segment.address);
    for pair in segments.windows(2) {
        ensure!(
            pair[0].address + pair[0].memory_size <= pair[1].address,
            "overlapping ELF PT_LOAD physical ranges"
        );
    }
    let entry = entry.context("ELF has no Xen PHYS32_ENTRY PVH note")?;
    // PVH enters 32-bit protected mode without paging or NX. Linux may put
    // its .init.text entry in an RW PT_LOAD, so PF_X is not a requirement.
    ensure!(
        entry != 0
            && segments.iter().any(|segment| {
                segment.address <= entry && entry < segment.address + segment.file.len() as u64
            }),
        "PVH entry is not in a file-backed PT_LOAD"
    );
    Ok(ElfImage { segments, entry })
}

fn parse_notes(mut notes: &[u8], entry: &mut Option<u64>) -> Result<()> {
    while !notes.is_empty() {
        ensure!(notes.len() >= 12, "truncated ELF note header");
        let namesz = u32_at(notes, 0) as u64;
        let descsz = u32_at(notes, 4) as u64;
        let kind = u32_at(notes, 8);
        let padded_name = namesz.checked_add(3).context("ELF note name overflow")? & !3;
        let padded_desc = descsz
            .checked_add(3)
            .context("ELF note descriptor overflow")?
            & !3;
        let name = file_range(notes, 12, namesz)?;
        let desc_start = 12u64
            .checked_add(padded_name)
            .context("ELF note offset overflow")?;
        let desc = file_range(notes, desc_start, descsz)?;
        let total = desc_start
            .checked_add(padded_desc)
            .context("ELF note size overflow")?;
        ensure!(total <= notes.len() as u64, "truncated ELF note padding");
        if &notes[name] == b"Xen\0" && kind == 18 {
            ensure!(
                descsz == 4 || descsz == 8,
                "PHYS32_ENTRY note must contain a 4- or 8-byte address"
            );
            ensure!(entry.is_none(), "duplicate Xen PHYS32_ENTRY note");
            let address = if descsz == 4 {
                u32_at(&notes[desc], 0) as u64
            } else {
                u64_at(&notes[desc], 0)
            };
            ensure!(
                address < FOUR_GIB,
                "PHYS32_ENTRY exceeds the PVH 32-bit address space"
            );
            *entry = Some(address);
        }
        notes = &notes[total as usize..];
    }
    Ok(())
}

/// Each vCPU is one single-threaded package. This topology needs no guessed
/// final vCPU count, so an independently recorded vCPU set can grow later.
/// APIC IDs, CPUID topology IDs, and MADT processor IDs are the same `id`.
fn filter_cpuid(cpuid: &mut CpuId, id: u32) {
    for leaf in cpuid.as_mut_slice() {
        match leaf.function {
            1 => {
                leaf.ebx = (leaf.ebx & 0x0000_ffff) | (1 << 16) | (id << 24);
                leaf.ecx = (leaf.ecx | (1 << 31)) & !((1 << 3) | (1 << 5) | (1 << 6));
                leaf.edx &= !(1 << 28); // No SMT in a package.
            }
            4 | 0x8000_001d => leaf.eax &= 0x3fff, // One core, one cache-sharing thread.
            5 | 6 | 0xa | 0xf | 0x10 | 0x12 | 0x14 | 0x8000_000a | 0x8000_001f => {
                leaf.eax = 0;
                leaf.ebx = 0;
                leaf.ecx = 0;
                leaf.edx = 0;
            }
            7 if leaf.index == 0 => {
                // No nested virtualization, SGX, PT, RDT or per-process AMX permission.
                leaf.ebx &= !((1 << 2) | (1 << 12) | (1 << 15) | (1 << 25));
                leaf.ecx &= !(1 << 30);
                leaf.edx &= !((1 << 22) | (1 << 24) | (1 << 25));
            }
            7 if leaf.index == 1 => leaf.eax &= !(1 << 21), // AMX-FP16.
            0xb | 0x1f => {
                leaf.eax = 0;
                leaf.ebx = u32::from(leaf.index < 2);
                leaf.ecx = leaf.index
                    | if leaf.index == 0 {
                        1 << 8
                    } else if leaf.index == 1 {
                        2 << 8
                    } else {
                        0
                    };
                leaf.edx = id;
            }
            0xd if leaf.index == 0 => leaf.eax &= !((1 << 8) | (1 << 17) | (1 << 18)),
            0xd if leaf.index == 1 => leaf.ecx &= !(1 << 8),
            0xd if matches!(leaf.index, 8 | 17 | 18) => {
                leaf.eax = 0;
                leaf.ebx = 0;
                leaf.ecx = 0;
                leaf.edx = 0;
            }
            0x8000_0001 => leaf.ecx &= !(1 << 2), // No SVM.
            0x8000_0008 => leaf.ecx &= !0xf0ff,   // One core/package, no core-ID bits.
            0x8000_001e => {
                leaf.eax = id;
                leaf.ebx = 0;
                leaf.ecx = 0;
                leaf.edx = 0;
            }
            _ => {}
        }
    }
}

fn pvh_sregs(id: u32) -> kvm_sregs {
    let code = kvm_segment {
        base: 0,
        limit: u32::MAX,
        selector: 8,
        type_: 11,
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
    let data = kvm_segment {
        selector: 16,
        type_: 3,
        ..code
    };
    kvm_sregs {
        cs: code,
        ds: data,
        es: data,
        fs: data,
        gs: data,
        ss: data,
        tr: kvm_segment {
            base: 0,
            limit: 0x67,
            selector: 24,
            type_: 11,
            present: 1,
            ..Default::default()
        },
        ldt: kvm_segment {
            unusable: 1,
            ..Default::default()
        },
        gdt: kvm_dtable {
            base: GDT_ADDR,
            limit: 31,
            ..Default::default()
        },
        idt: kvm_dtable {
            base: IDT_ADDR,
            limit: 7,
            ..Default::default()
        },
        cr0: 1,
        cr3: 0,
        cr4: 0,
        efer: 0,
        apic_base: x86_64::LAPIC_START | (1 << 11) | if id == 0 { 1 << 8 } else { 0 },
        ..Default::default()
    }
}

/// Must be called after the VM's in-kernel IRQ chip exists. Only the BSP runs
/// the PHYS32_ENTRY. APs stay uninitialized until Linux sends INIT/SIPI.
pub fn configure_vcpu(
    vcpu: &VcpuFd,
    id: u32,
    kvm: &crate::KvmContext,
    entry: u64,
    start_info: u64,
) -> Result<()> {
    ensure!(
        id < MAX_VCPUS && (id as usize) < kvm.fd.get_max_vcpus(),
        "unsupported vCPU ID {id}"
    );
    ensure!(
        entry > 0
            && entry < FOUR_GIB
            && start_info > 0
            && start_info < FOUR_GIB
            && start_info.is_multiple_of(4),
        "PVH entry/start_info must be valid 32-bit physical addresses"
    );
    let mut cpuid = kvm
        .fd
        .get_supported_cpuid(KVM_MAX_CPUID_ENTRIES)
        .context("get KVM CPUID")?;
    filter_cpuid(&mut cpuid, id);
    vcpu.set_cpuid2(&cpuid).context("set filtered vCPU CPUID")?;
    vcpu.set_sregs(&pvh_sregs(id))
        .context("set PVH protected-mode segments")?;
    vcpu.set_regs(&kvm_regs {
        rip: entry,
        rbx: start_info,
        rflags: 2,
        ..Default::default()
    })
    .context("set PVH entry and EBX start_info")?;
    vcpu.set_fpu(&kvm_fpu {
        fcw: 0x37f,
        mxcsr: 0x1f80,
        ..Default::default()
    })
    .context("set reset FPU state")?;
    let mut lapic = vcpu
        .get_lapic()
        .context("get LAPIC (create IRQ chip before configuring vCPUs)")?;
    for (offset, value) in [
        (0x20, id << 24),
        (0x350, (7 << 8) | if id == 0 { 0 } else { 1 << 16 }),
        (0x360, 4 << 8),
    ] {
        for (index, byte) in value.to_le_bytes().iter().enumerate() {
            lapic.regs[offset + index] = *byte as i8;
        }
    }
    vcpu.set_lapic(&lapic)
        .context("set LAPIC ID and LINT delivery modes")?;
    vcpu.set_mp_state(kvm_mp_state {
        mp_state: if id == 0 {
            KVM_MP_STATE_RUNNABLE
        } else {
            KVM_MP_STATE_UNINITIALIZED
        },
    })
    .context("set BSP/AP MP state")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use kvm_bindings::kvm_cpuid_entry2;

    use super::*;

    fn elf() -> Vec<u8> {
        let mut image = vec![0; 0x200];
        image[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
        image[16..18].copy_from_slice(&2u16.to_le_bytes());
        image[18..20].copy_from_slice(&62u16.to_le_bytes());
        put32(&mut image, 20, 1);
        put64(&mut image, 24, 0xffff_ffff_8100_0000); // Not the physical PVH entry.
        put64(&mut image, 32, 64);
        image[52..54].copy_from_slice(&64u16.to_le_bytes());
        image[54..56].copy_from_slice(&56u16.to_le_bytes());
        image[56..58].copy_from_slice(&2u16.to_le_bytes());
        put32(&mut image, 64, 1);
        put32(&mut image, 68, 5);
        put64(&mut image, 72, 0x100);
        put64(&mut image, 80, 0xffff_ffff_8100_0000);
        put64(&mut image, 88, 0x10_0000);
        put64(&mut image, 96, 0x40);
        put64(&mut image, 104, 0x1000);
        put64(&mut image, 112, 1);
        put32(&mut image, 120, 4);
        put64(&mut image, 128, 0x180);
        put64(&mut image, 152, 20);
        put32(&mut image, 0x180, 4);
        put32(&mut image, 0x184, 4);
        put32(&mut image, 0x188, 18);
        image[0x18c..0x190].copy_from_slice(b"Xen\0");
        put32(&mut image, 0x190, 0x10_0000);
        image[0x100..0x140].fill(0x90);
        image
    }

    fn elf_with_note(descriptor: &[u8]) -> Vec<u8> {
        let mut image = elf();
        put32(&mut image, 0x184, descriptor.len() as u32);
        let padded_size = (descriptor.len() + 3) & !3;
        put64(&mut image, 152, (16 + padded_size) as u64);
        image[0x190..0x190 + padded_size].fill(0);
        image[0x190..0x190 + descriptor.len()].copy_from_slice(descriptor);
        image
    }

    fn entry_descriptors(entry: u64) -> [Vec<u8>; 2] {
        [
            (entry as u32).to_le_bytes().to_vec(),
            entry.to_le_bytes().to_vec(),
        ]
    }

    #[test]
    fn reads_four_and_eight_byte_physical_notes_not_elf_virtual_entry_and_keeps_bss() {
        for entry in [0x10_0000, 0x10_003f] {
            for descriptor in entry_descriptors(entry) {
                let result = parse_elf(&elf_with_note(&descriptor)).unwrap();
                assert_eq!(result.entry, entry);
                assert_eq!(result.segments.len(), 1);
                assert_eq!(result.segments[0].file, 0x100..0x140);
                assert_eq!(result.segments[0].memory_size, 0x1000);
            }
        }
    }

    #[test]
    fn accepts_entry_in_a_file_backed_rw_segment() {
        for descriptor in entry_descriptors(0x0160_003f) {
            let mut image = elf_with_note(&descriptor);
            image[56..58].copy_from_slice(&3u16.to_le_bytes());
            let ph = image[64..120].to_vec();
            image[176..232].copy_from_slice(&ph);
            put32(&mut image, 180, 6); // PF_R | PF_W, no PF_X.
            put64(&mut image, 200, 0x0160_0000);
            let parsed = parse_elf(&image).unwrap();
            assert_eq!(parsed.entry, 0x0160_003f);
            assert_eq!(parsed.segments.len(), 2);
            assert_eq!(parsed.segments[1].address, 0x0160_0000);
        }
    }

    #[test]
    fn rejects_phys32_note_sizes_and_eight_byte_address_overflow() {
        for size in [0, 1, 2, 3, 5, 6, 7, 9, 12, 16] {
            let image = elf_with_note(&vec![0; size]);
            assert!(
                parse_elf(&image)
                    .unwrap_err()
                    .to_string()
                    .contains("4- or 8-byte"),
                "descriptor size {size}"
            );
        }
        for entry in [FOUR_GIB, FOUR_GIB + 0x10_0000, u64::MAX] {
            let image = elf_with_note(&entry.to_le_bytes());
            assert!(
                parse_elf(&image)
                    .unwrap_err()
                    .to_string()
                    .contains("32-bit address space"),
                "entry {entry:#x}"
            );
        }
    }

    #[test]
    fn rejects_zero_bss_only_and_outside_entries_even_in_rw_segments() {
        for (entry, filesz) in [
            (0, 0x40),
            (0x0f_ffff, 0x40),
            (0x10_0000, 0), // An entirely BSS-only PT_LOAD.
            (0x10_0040, 0x40),
            (0x10_0800, 0x40),
            (0x10_1000, 0x40),
            (0xffff_ffff, 0x40),
        ] {
            for descriptor in entry_descriptors(entry) {
                let mut image = elf_with_note(&descriptor);
                put32(&mut image, 68, 6);
                put64(&mut image, 96, filesz);
                assert!(
                    parse_elf(&image)
                        .unwrap_err()
                        .to_string()
                        .contains("PVH entry is not in a file-backed PT_LOAD"),
                    "entry {entry:#x}, descriptor size {}",
                    descriptor.len()
                );
            }
        }
    }

    #[test]
    fn every_truncated_input_is_an_error_not_a_panic() {
        for descriptor in entry_descriptors(0x10_0000) {
            let image = elf_with_note(&descriptor);
            let end = 0x190 + descriptor.len();
            for length in 0..end {
                assert!(parse_elf(&image[..length]).is_err(), "length {length}");
            }
            // File bytes after the last program-header-backed range are irrelevant.
            assert!(parse_elf(&image[..end]).is_ok());
        }
    }

    #[test]
    fn rejects_wrong_elf_kind_arch_endian_and_header_sizes() {
        for (offset, value) in [
            (0, 0),
            (4, 1),
            (5, 2),
            (6, 0),
            (16, 3),
            (18, 3),
            (20, 0),
            (52, 63),
            (54, 55),
            (56, 0),
        ] {
            let mut image = elf();
            image[offset] = value;
            assert!(parse_elf(&image).is_err(), "offset {offset}");
        }
        let mut image = elf();
        image[56..58].copy_from_slice(&0xffffu16.to_le_bytes());
        assert!(parse_elf(&image).is_err());
    }

    #[test]
    fn rejects_file_physical_virtual_and_table_overflows() {
        for (offset, value) in [
            (32, u64::MAX),
            (32, 1),
            (72, u64::MAX),
            (96, u64::MAX),
            (88, u64::MAX),
            (80, u64::MAX),
            (104, u64::MAX),
            (128, u64::MAX),
            (152, u64::MAX),
            (88, FOUR_GIB),
            (88, 0),
            (96, 0x1001),
        ] {
            let mut image = elf();
            put64(&mut image, offset, value);
            assert!(parse_elf(&image).is_err(), "offset {offset}, value {value}");
        }
    }

    #[test]
    fn rejects_bad_section_table_metadata() {
        let mut image = elf();
        put64(&mut image, 40, 0x1c0);
        image[58..60].copy_from_slice(&64u16.to_le_bytes());
        image[60..62].copy_from_slice(&1u16.to_le_bytes());
        assert!(parse_elf(&image).is_ok());
        for (offset, value) in [(58, 63), (60, 0), (60, 2), (62, 1)] {
            let mut bad = image.clone();
            bad[offset] = value;
            assert!(parse_elf(&bad).is_err());
        }
        put64(&mut image, 40, 0);
        assert!(parse_elf(&image).is_err());
    }

    #[test]
    fn rejects_alignment_missing_note_and_duplicate_notes() {
        for align in [3, 4096] {
            let mut image = elf();
            put64(&mut image, 112, align);
            assert!(parse_elf(&image).is_err());
        }
        for (offset, value) in [(0x188, 17), (0x18c, b'x')] {
            let mut image = elf();
            image[offset] = value;
            assert!(parse_elf(&image).is_err());
        }
        for first in entry_descriptors(0x10_0000) {
            for second in entry_descriptors(0x10_0000) {
                let mut image = elf_with_note(&first);
                let other = elf_with_note(&second);
                let note = &other[0x180..0x190 + second.len()];
                let end = 0x190 + first.len();
                image[end..end + note.len()].copy_from_slice(note);
                put64(&mut image, 152, (16 + first.len() + note.len()) as u64);
                assert!(
                    parse_elf(&image)
                        .unwrap_err()
                        .to_string()
                        .contains("duplicate")
                );
            }
        }
    }

    #[test]
    fn notes_have_checked_lengths_and_required_padding() {
        for offset in [0x180, 0x184] {
            let mut image = elf();
            put32(&mut image, offset, u32::MAX);
            assert!(parse_elf(&image).is_err());
        }
        for size in [0, 1, 11, 12, 19, 21] {
            let mut image = elf();
            put64(&mut image, 152, size);
            assert!(parse_elf(&image).is_err());
        }
        let mut notes = vec![0; 20];
        put32(&mut notes, 0, 3);
        put32(&mut notes, 4, 1);
        notes[12..15].copy_from_slice(b"GNU");
        let mut entry = None;
        parse_notes(&notes, &mut entry).unwrap();
        assert!(entry.is_none());
        assert!(parse_notes(&notes[..17], &mut entry).is_err());
    }

    #[test]
    fn rejects_segment_overlap_including_bss_but_accepts_adjacency() {
        let mut image = elf();
        image[56..58].copy_from_slice(&3u16.to_le_bytes());
        let ph = image[64..120].to_vec();
        image[176..232].copy_from_slice(&ph);
        put64(&mut image, 200, 0x10_0800);
        assert!(parse_elf(&image).is_err());
        put64(&mut image, 200, 0x10_1000);
        assert_eq!(parse_elf(&image).unwrap().segments.len(), 2);
    }

    #[test]
    fn arbitrary_header_and_note_mutations_never_panic() {
        let image = elf();
        for offset in 0..image.len() {
            for byte in [0, 1, 0x7f, 0xff] {
                let mut mutated = image.clone();
                mutated[offset] = byte;
                let _ = parse_elf(&mutated);
            }
        }
    }

    fn load_plan(image: Vec<u8>) -> BootPlan {
        let parsed = parse_elf(&image).unwrap();
        BootPlan {
            kernel: image,
            segments: parsed.segments,
            entry: parsed.entry,
            ledger: GpaLedger::default(),
            payloads: vec![Payload {
                address: START_INFO_ADDR,
                bytes: start_info_bytes(CMDLINE_ADDR, Some((0x20_0000, 1234)), &[]).unwrap(),
            }],
        }
    }

    #[test]
    fn load_writes_file_bytes_and_zeroes_bss_on_each_load() {
        let memory =
            vm_memory::GuestMemoryMmap::<()>::from_ranges(&[(GuestAddress(0), 0x20_0000)]).unwrap();
        let plan = load_plan(elf());
        memory
            .write_slice(&vec![0xa5; 0x1001], GuestAddress(plan.entry))
            .unwrap();
        plan.load_into(&memory).unwrap();
        let mut loaded = vec![0; 0x1001];
        memory
            .read_slice(&mut loaded, GuestAddress(plan.entry))
            .unwrap();
        assert_eq!(&loaded[..0x40], &[0x90; 0x40]);
        assert!(loaded[0x40..0x1000].iter().all(|b| *b == 0));
        assert_eq!(loaded[0x1000], 0xa5); // Do not touch the adjacent byte.
        let mut info = vec![0; MEMMAP_OFFSET];
        memory
            .read_slice(&mut info, GuestAddress(START_INFO_ADDR))
            .unwrap();
        assert_eq!(info, plan.payloads[0].bytes);
        memory
            .write_slice(&vec![0xff; 0x1000], GuestAddress(plan.entry))
            .unwrap();
        plan.load_into(&memory).unwrap();
        memory
            .read_slice(&mut loaded, GuestAddress(plan.entry))
            .unwrap();
        assert!(loaded[0x40..0x1000].iter().all(|b| *b == 0));
    }

    #[test]
    fn load_checks_all_ranges_before_any_write_and_spans_adjacent_regions() {
        let plan = load_plan(elf());
        // The kernel is present, but start_info is absent. Prevalidation must
        // prevent a partially written image even though the first segment fits.
        let memory =
            vm_memory::GuestMemoryMmap::<()>::from_ranges(&[(GuestAddress(0x10_0000), 0x1000)])
                .unwrap();
        memory
            .write_slice(&[0xa5; 64], GuestAddress(plan.entry))
            .unwrap();
        assert!(plan.load_into(&memory).is_err());
        let mut bytes = [0; 64];
        memory
            .read_slice(&mut bytes, GuestAddress(plan.entry))
            .unwrap();
        assert_eq!(bytes, [0xa5; 64]);
        let memory = vm_memory::GuestMemoryMmap::<()>::from_ranges(&[
            (GuestAddress(START_INFO_ADDR), MEMMAP_OFFSET),
            (GuestAddress(0x10_0000), 0x20),
            (GuestAddress(0x10_0020), 0xfe0),
        ])
        .unwrap();
        plan.load_into(&memory).unwrap();
        memory
            .read_slice(&mut bytes, GuestAddress(plan.entry))
            .unwrap();
        assert_eq!(bytes, [0x90; 64]);
        let memory = vm_memory::GuestMemoryMmap::<()>::from_ranges(&[
            (GuestAddress(START_INFO_ADDR), MEMMAP_OFFSET),
            (GuestAddress(0x10_0000), 0x20),
            (GuestAddress(0x10_0021), 0xfdf),
        ])
        .unwrap();
        assert!(plan.load_into(&memory).is_err());
    }

    #[test]
    fn start_info_module_gdt_and_reserved_fields_match_the_protocol() {
        for module in [None, Some((FOUR_GIB + 0x1000, 1234))] {
            let bytes = start_info_bytes(CMDLINE_ADDR, module, &[]).unwrap();
            assert_eq!(bytes.len(), MEMMAP_OFFSET);
            assert_eq!(u32_at(&bytes, 0), START_MAGIC);
            assert_eq!(u32_at(&bytes, 4), 1);
            assert_eq!(u32_at(&bytes, 8), 0);
            assert_eq!(u32_at(&bytes, 12), u32::from(module.is_some()));
            assert_eq!(
                u64_at(&bytes, 16),
                if module.is_some() {
                    START_INFO_ADDR + 56
                } else {
                    0
                }
            );
            assert_eq!(u64_at(&bytes, 24), CMDLINE_ADDR);
            assert_eq!(u64_at(&bytes, 32), RSDP_ADDR);
            assert_eq!(u64_at(&bytes, 40), START_INFO_ADDR + MEMMAP_OFFSET as u64);
            assert_eq!(u32_at(&bytes, 48), 0);
            assert_eq!(u32_at(&bytes, 52), 0);
            assert_eq!(u64_at(&bytes, 56), module.map_or(0, |m| m.0));
            assert_eq!(u64_at(&bytes, 64), module.map_or(0, |m| m.1));
            assert_eq!(&bytes[72..128], &[0; 56]);
            let gdt = (GDT_ADDR - START_INFO_ADDR) as usize;
            assert_eq!(u64_at(&bytes, gdt), 0);
            assert_eq!(u64_at(&bytes, gdt + 8), 0x00cf_9b00_0000_ffff);
            assert_eq!(u64_at(&bytes, gdt + 16), 0x00cf_9300_0000_ffff);
            assert_eq!(u64_at(&bytes, gdt + 24), 0x0000_8b00_0000_0067);
            assert!(
                bytes[(IDT_ADDR - START_INFO_ADDR) as usize..]
                    .iter()
                    .all(|b| *b == 0)
            );
        }
    }

    #[test]
    fn command_line_is_nul_terminated_bounded_and_virtio_by_default() {
        assert_eq!(command_line(None).unwrap(), b"console=hvc0\0");
        assert_eq!(command_line(Some("")).unwrap(), [0]);
        assert_eq!(
            command_line(Some("console=hvc0 root=/dev/vda")).unwrap(),
            b"console=hvc0 root=/dev/vda\0"
        );
        assert!(command_line(Some("a\0b")).is_err());
        assert!(command_line(Some("\u{4f60}\u{597d}")).is_err());
        assert!(command_line(Some(&"a".repeat(CMDLINE_LIMIT))).is_err());
        assert_eq!(
            command_line(Some(&"a".repeat(CMDLINE_LIMIT - 1)))
                .unwrap()
                .len(),
            CMDLINE_LIMIT
        );
    }

    #[test]
    fn protected_mode_is_flat_32_bit_without_paging_or_long_mode() {
        for id in [0, 1, MAX_VCPUS - 1] {
            let regs = pvh_sregs(id);
            assert_eq!(regs.cr0, 1);
            assert_eq!(regs.cr3, 0);
            assert_eq!(regs.cr4, 0);
            assert_eq!(regs.efer, 0);
            assert_eq!(
                (
                    regs.cs.base,
                    regs.cs.limit,
                    regs.cs.db,
                    regs.cs.l,
                    regs.cs.type_
                ),
                (0, u32::MAX, 1, 0, 11)
            );
            for data in [regs.ds, regs.es, regs.ss, regs.fs, regs.gs] {
                assert_eq!(
                    (data.base, data.limit, data.selector, data.db, data.type_),
                    (0, u32::MAX, 16, 1, 3)
                );
            }
            assert_eq!(
                (
                    regs.tr.base,
                    regs.tr.limit,
                    regs.tr.selector,
                    regs.tr.type_,
                    regs.tr.s
                ),
                (0, 0x67, 24, 11, 0)
            );
            assert_eq!((regs.gdt.base, regs.gdt.limit), (GDT_ADDR, 31));
            assert_eq!((regs.idt.base, regs.idt.limit), (IDT_ADDR, 7));
            assert_eq!(regs.apic_base & (1 << 8) != 0, id == 0);
            assert_eq!(regs.apic_base & (1 << 10), 0); // Initially xAPIC.
        }
    }

    #[test]
    fn cpuid_topology_and_feature_filtering_are_per_vcpu_and_idempotent() {
        let functions = [
            1,
            4,
            5,
            6,
            7,
            0xa,
            0xb,
            0xf,
            0x10,
            0x12,
            0x14,
            0x1f,
            0x8000_0001,
            0x8000_0008,
            0x8000_000a,
            0x8000_001d,
            0x8000_001e,
        ];
        let mut entries: Vec<_> = functions
            .into_iter()
            .map(|function| kvm_cpuid_entry2 {
                function,
                eax: u32::MAX,
                ebx: u32::MAX,
                ecx: u32::MAX,
                edx: u32::MAX,
                ..Default::default()
            })
            .collect();
        for function in [0xb, 0x1f] {
            for index in [1, 2] {
                entries.push(kvm_cpuid_entry2 {
                    function,
                    index,
                    ..Default::default()
                });
            }
        }
        for index in [0, 1, 8, 17, 18] {
            entries.push(kvm_cpuid_entry2 {
                function: 0xd,
                index,
                eax: u32::MAX,
                ecx: u32::MAX,
                ..Default::default()
            });
        }
        for id in [0, 1, MAX_VCPUS - 1] {
            let mut cpuid = CpuId::from_entries(&entries).unwrap();
            filter_cpuid(&mut cpuid, id);
            let leaf = |function, index| {
                *cpuid
                    .as_slice()
                    .iter()
                    .find(|l| l.function == function && l.index == index)
                    .unwrap()
            };
            assert_eq!(leaf(1, 0).ebx >> 24, id);
            assert_eq!((leaf(1, 0).ebx >> 16) & 255, 1);
            assert_eq!(leaf(1, 0).ecx & ((1 << 3) | (1 << 5) | (1 << 6)), 0);
            assert_ne!(leaf(1, 0).ecx & (1 << 31), 0);
            assert_eq!(leaf(1, 0).edx & (1 << 28), 0);
            assert_eq!(leaf(4, 0).eax >> 14, 0);
            assert_eq!(leaf(0x8000_001e, 0).eax, id);
            for function in [0xb, 0x1f] {
                for index in [0, 1, 2] {
                    assert_eq!(leaf(function, index).edx, id);
                    assert_eq!(leaf(function, index).ebx, u32::from(index < 2));
                }
            }
            for function in [5, 6, 0xa, 0xf, 0x10, 0x12, 0x14, 0x8000_000a] {
                let leaf = leaf(function, 0);
                assert_eq!([leaf.eax, leaf.ebx, leaf.ecx, leaf.edx], [0; 4]);
            }
            assert_eq!(
                leaf(7, 0).ebx & ((1 << 2) | (1 << 12) | (1 << 15) | (1 << 25)),
                0
            );
            assert_eq!(leaf(7, 0).edx & ((1 << 22) | (1 << 24) | (1 << 25)), 0);
            assert_eq!(leaf(0xd, 0).eax & ((1 << 8) | (1 << 17) | (1 << 18)), 0);
            let once = cpuid.clone();
            filter_cpuid(&mut cpuid, id);
            assert_eq!(cpuid, once);
        }
    }

    // These tests use the real memory planner and its replay protocol.
    mod planning_tests {
        use super::*;
        use crate::memory::{MapRequest, PhysBits, RamSize};

        fn map(mib: u32) -> (AddressMap, MemoryLayout) {
            let map = AddressMap::plan(
                &MapRequest {
                    boot_ram: RamSize::from_mib(mib).unwrap(),
                },
                PhysBits::new(40).unwrap(),
            )
            .unwrap();
            let layout = MemoryLayout::boot(&map);
            (map, layout)
        }

        #[test]
        fn boot_allocations_are_complete_disjoint_and_replay_exactly() {
            let (map, layout) = map(128);
            let plan = BootPlan::from_images(elf(), None, Some(vec![0xa5; 8193]), 2, &map, &layout)
                .unwrap();
            assert_eq!(plan.pvh_entry(), 0x10_0000);
            assert_eq!(plan.start_info(), START_INFO_ADDR);
            let grants: Vec<_> = plan.ledger().grants().cloned().collect();
            assert_eq!(grants.len(), 6);
            for owner in [
                Owner::LegacyHole,
                Owner::BootInfo,
                Owner::Cmdline,
                Owner::AcpiTables,
                Owner::Kernel,
                Owner::Initrd,
            ] {
                assert_eq!(
                    grants.iter().filter(|grant| grant.owner == owner).count(),
                    1
                );
            }
            for pair in grants.windows(2) {
                assert!(pair[0].range.end().0 <= pair[1].range.start().0);
            }
            assert_eq!(
                GpaLedger::replay(&map, grants.clone()).unwrap(),
                *plan.ledger()
            );
            let acpi = grants
                .iter()
                .find(|grant| grant.owner == Owner::AcpiTables)
                .unwrap();
            assert_eq!(acpi.range.start().0, RSDP_ADDR);
            assert!(acpi.range.end().0 <= x86_64::LEGACY_HOLE_START);
            let info = plan
                .payloads
                .iter()
                .find(|p| p.address == START_INFO_ADDR)
                .unwrap();
            let entries = e820(&layout, plan.ledger());
            assert_eq!(u32_at(&info.bytes, 48) as usize, entries.len());
            assert_eq!(info.bytes.len(), MEMMAP_OFFSET + 24 * entries.len());
            for (index, (range, kind)) in entries.iter().enumerate() {
                let offset = MEMMAP_OFFSET + index * 24;
                assert_eq!(u64_at(&info.bytes, offset), range.start().0);
                assert_eq!(u64_at(&info.bytes, offset + 8), range.len().get());
                assert_eq!(
                    u32_at(&info.bytes, offset + 16),
                    match kind {
                        E820Kind::Ram => 1,
                        E820Kind::Reserved => 2,
                        E820Kind::Acpi => 3,
                    }
                );
                assert_eq!(u32_at(&info.bytes, offset + 20), 0);
            }
            let initrd = grants.iter().find(|g| g.owner == Owner::Initrd).unwrap();
            assert_eq!(initrd.range.start().0 % 4096, 0);
            assert_eq!(u64_at(&info.bytes, 56), initrd.range.start().0);
            assert_eq!(u64_at(&info.bytes, 64), 8193);
            let memory =
                vm_memory::GuestMemoryMmap::<()>::from_ranges(&[(GuestAddress(0), 128 << 20)])
                    .unwrap();
            plan.load_into(&memory).unwrap();
            let mut bytes = vec![0; 8193];
            memory.read_slice(&mut bytes, initrd.range.start()).unwrap();
            assert_eq!(bytes, vec![0xa5; 8193]);
        }

        #[test]
        fn high_memory_initrd_and_no_initrd_are_both_described_correctly() {
            for initrd in [None, Some(vec![0x5a; 17])] {
                let (map, layout) = map(4096);
                let plan = BootPlan::from_images(
                    elf(),
                    Some("root=/dev/vda console=hvc0"),
                    initrd.clone(),
                    1,
                    &map,
                    &layout,
                )
                .unwrap();
                let info = plan
                    .payloads
                    .iter()
                    .find(|p| p.address == START_INFO_ADDR)
                    .unwrap();
                assert_eq!(u32_at(&info.bytes, 12), u32::from(initrd.is_some()));
                if initrd.is_some() {
                    assert!(u64_at(&info.bytes, 56) >= FOUR_GIB);
                    assert_eq!(u64_at(&info.bytes, 64), 17);
                } else {
                    assert_eq!(u64_at(&info.bytes, 16), 0);
                    assert!(plan.ledger().grants().all(|g| g.owner != Owner::Initrd));
                }
            }
        }

        #[test]
        fn rejects_fixed_platform_collisions_and_unbacked_layouts() {
            let (map, layout) = map(128);
            for address in [
                CMDLINE_ADDR,
                START_INFO_ADDR,
                RSDP_ADDR,
                x86_64::LEGACY_HOLE_START,
                x86_64::MMIO32_START - 0x800,
            ] {
                let mut image = elf();
                put64(&mut image, 88, address);
                put32(&mut image, 0x190, address as u32);
                assert!(
                    BootPlan::from_images(image, None, None, 1, &map, &layout).is_err(),
                    "address {address:#x}"
                );
            }
            assert!(
                BootPlan::from_images(elf(), None, None, 1, &map, &MemoryLayout::default())
                    .is_err()
            );
            assert!(BootPlan::from_images(elf(), None, Some(vec![]), 1, &map, &layout).is_err());
            assert!(
                BootPlan::from_images(elf(), Some("bad\0line"), None, 1, &map, &layout).is_err()
            );
        }

        #[test]
        fn load_uses_the_memory_view_capability() {
            let kvm = match crate::KvmContext::from_dev_path("/dev/kvm") {
                Ok(kvm) => kvm,
                Err(error) => {
                    eprintln!("KVM unavailable: {error:#}");
                    return;
                }
            };
            let vm = match kvm.fd.create_vm() {
                Ok(vm) => vm,
                Err(error) => {
                    eprintln!("KVM_CREATE_VM unavailable: {error}");
                    return;
                }
            };
            let (map, layout) = map(16);
            let plan = BootPlan::from_images(elf(), None, None, 2, &map, &layout).unwrap();
            let memory = crate::memory::GuestMemory::realize(
                &vm,
                map,
                plan.ledger().clone(),
                &layout,
                &crate::memory::Backing::AnonymousPrivate,
            )
            .unwrap();
            let view = memory.view();
            plan.load(&view).unwrap();
            let guard = view.memory();
            let mut magic = [0; 4];
            guard
                .read_slice(&mut magic, GuestAddress(plan.start_info()))
                .unwrap();
            assert_eq!(magic, START_MAGIC.to_le_bytes());
        }

        #[test]
        fn layout_coverage_detects_gaps_overflow_and_unsorted_regions() {
            let ranges = [
                GpaRange::new(GuestAddress(0x2000), 0x1000).unwrap(),
                GpaRange::new(GuestAddress(0x1000), 0x1000).unwrap(),
            ];
            assert!(covered(&ranges, 0x1000, 0x2000));
            assert!(!covered(&ranges, 0x1000, 0x2001));
            assert!(!covered(&ranges, 0xfff, 2));
            assert!(!covered(&ranges, u64::MAX, 2));
        }
    }

    #[test]
    fn kvm_bsp_and_ap_state_round_trip() {
        let kvm = match crate::KvmContext::from_dev_path("/dev/kvm") {
            Ok(kvm) => kvm,
            Err(error) => {
                eprintln!("KVM unavailable, cannot run ioctl test: {error:#}");
                return;
            }
        };
        // An accessible KVM device does not imply KVM_CREATE_VM is permitted.
        let vm = match kvm.fd.create_vm() {
            Ok(vm) => vm,
            Err(error) => {
                eprintln!("KVM_CREATE_VM unavailable: {error}");
                return;
            }
        };
        vm.create_irq_chip().unwrap();
        for id in [0, 1] {
            let vcpu = vm.create_vcpu(id as u64).unwrap();
            configure_vcpu(&vcpu, id, &kvm, 0x10_0000, START_INFO_ADDR).unwrap();
            let regs = vcpu.get_regs().unwrap();
            assert_eq!(
                (regs.rip, regs.rbx, regs.rflags),
                (0x10_0000, START_INFO_ADDR, 2)
            );
            let sregs = vcpu.get_sregs().unwrap();
            assert_eq!((sregs.cr0, sregs.cr4, sregs.efer), (1, 0, 0));
            assert_eq!(sregs.cs.l, 0);
            assert_eq!(
                vcpu.get_mp_state().unwrap().mp_state,
                if id == 0 {
                    KVM_MP_STATE_RUNNABLE
                } else {
                    KVM_MP_STATE_UNINITIALIZED
                }
            );
            let lapic = vcpu.get_lapic().unwrap();
            let id_bytes: Vec<_> = lapic.regs[0x20..0x24].iter().map(|b| *b as u8).collect();
            assert_eq!(u32::from_le_bytes(id_bytes.try_into().unwrap()), id << 24);
            let cpuid = vcpu.get_cpuid2(KVM_MAX_CPUID_ENTRIES).unwrap();
            assert_eq!(
                cpuid
                    .as_slice()
                    .iter()
                    .find(|l| l.function == 1)
                    .unwrap()
                    .ebx
                    >> 24,
                id
            );
            assert!(configure_vcpu(&vcpu, MAX_VCPUS, &kvm, 0x10_0000, START_INFO_ADDR).is_err());
            assert!(configure_vcpu(&vcpu, id, &kvm, FOUR_GIB, START_INFO_ADDR).is_err());
            if id == 0 {
                let memory =
                    vm_memory::GuestMemoryMmap::<()>::from_ranges(&[(GuestAddress(0), 0x20_0000)])
                        .unwrap();
                let region = memory.iter().next().unwrap();
                // The mapping outlives both registration and KVM_RUN. This
                // test removes the slot before releasing the host mapping.
                unsafe {
                    vm.set_user_memory_region(kvm_bindings::kvm_userspace_memory_region {
                        slot: 0,
                        flags: 0,
                        guest_phys_addr: 0,
                        memory_size: 0x20_0000,
                        userspace_addr: region.as_ptr() as u64,
                    })
                    .unwrap();
                }
                let mut image = elf();
                // 32-bit mov eax,[ebx]; mov edx,0xe9; out dx,eax; hlt.
                image[0x100..0x109].copy_from_slice(&[0x8b, 0x03, 0xba, 0xe9, 0, 0, 0, 0xef, 0xf4]);
                load_plan(image).load_into(&memory).unwrap();
                let mut vcpu = vcpu;
                match vcpu.run().unwrap() {
                    kvm_ioctls::VcpuExit::IoOut(port, data) => {
                        assert_eq!(port, 0xe9);
                        assert_eq!(data, START_MAGIC.to_le_bytes());
                    }
                    exit => panic!("unexpected PVH test entry exit: {exit:?}"),
                }
                unsafe {
                    vm.set_user_memory_region(kvm_bindings::kvm_userspace_memory_region {
                        slot: 0,
                        ..Default::default()
                    })
                    .unwrap();
                }
            }
        }
    }
}

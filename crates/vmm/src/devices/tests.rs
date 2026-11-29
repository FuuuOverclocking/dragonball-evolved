use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::FileExt;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use api::boot::BootConfig;
use api::disk::DiskConfig;
use api::machine::ConsoleConfig;
use kvm_ioctls::Kvm;
use vm_memory::{Bytes, GuestAddress, GuestMemoryMmap};

use super::pci::{DRIVER_OK, FEATURES_OK, ISR, NEEDS_RESET, NOTIFY, VERSION_1, next_status};
use super::queue::{Chain, Descriptor, QueueRecord};
use super::*;

fn ram() -> GuestMemoryMmap {
    GuestMemoryMmap::from_ranges(&[(GuestAddress(0), 16 << 20)]).unwrap()
}

fn ring() -> QueueRecord {
    QueueRecord {
        size: 8,
        enabled: true,
        desc: 0x1000,
        avail: 0x2000,
        used: 0x3000,
        next_avail: 0,
        next_used: 0,
    }
}

fn descriptor(
    memory: &GuestMemoryMmap,
    table: u64,
    index: u16,
    addr: u64,
    len: u32,
    flags: u16,
    next: u16,
) {
    let mut raw = [0; 16];
    raw[0..8].copy_from_slice(&addr.to_le_bytes());
    raw[8..12].copy_from_slice(&len.to_le_bytes());
    raw[12..14].copy_from_slice(&flags.to_le_bytes());
    raw[14..16].copy_from_slice(&next.to_le_bytes());
    memory
        .write_slice(&raw, GuestAddress(table + u64::from(index) * 16))
        .unwrap();
}

fn publish(memory: &GuestMemoryMmap, q: &QueueRecord, head: u16) {
    memory
        .write_slice(
            &head.to_le_bytes(),
            GuestAddress(q.avail + 4 + u64::from(q.next_avail % q.size) * 2),
        )
        .unwrap();
    memory
        .write_slice(
            &q.next_avail.wrapping_add(1).to_le_bytes(),
            GuestAddress(q.avail + 2),
        )
        .unwrap();
}

fn byte(memory: &GuestMemoryMmap, addr: u64) -> u8 {
    let mut data = [0];
    memory.read_slice(&mut data, GuestAddress(addr)).unwrap();
    data[0]
}

fn word(memory: &GuestMemoryMmap, addr: u64) -> u16 {
    let mut data = [0; 2];
    memory.read_slice(&mut data, GuestAddress(addr)).unwrap();
    u16::from_le_bytes(data)
}

#[test]
fn malicious_descriptor_metadata_is_rejected() {
    let memory = ram();
    let q = ring();
    publish(&memory, &q, 0);
    for (addr, len, flags, next) in [
        (0x4000, 1, 1, 0),         // cycle
        (0x4000, 1, 1, 8),         // out-of-bounds next
        (0x4000, 1, 4, 0),         // unnegotiated indirect
        (0x4000, 1, 8, 0),         // reserved flag
        (u64::MAX, 512, 2, 0),     // address overflow
        (0xc000_0000, 512, 2, 0),  // DMA into MMIO
        (0x4000, (9 << 20), 2, 0), // excessive staging
    ] {
        descriptor(&memory, q.desc, 0, addr, len, flags, next);
        assert!(q.peek(&memory).is_err());
        assert_eq!(q.next_avail, 0);
        assert_eq!(word(&memory, q.used + 2), 0);
    }
    publish(&memory, &q, 8);
    assert!(q.peek(&memory).is_err());
    memory
        .write_slice(&9u16.to_le_bytes(), GuestAddress(q.avail + 2))
        .unwrap();
    assert!(q.peek(&memory).is_err());
}

#[test]
fn queue_bounds_alignment_overlap_and_partial_config() {
    let memory = ram();
    let q = ring();
    assert!(q.validate(&memory).is_ok());
    for bad in [
        QueueRecord {
            desc: 0x1001,
            ..q.clone()
        },
        QueueRecord {
            avail: 0x2001,
            ..q.clone()
        },
        QueueRecord {
            used: 0x3002,
            ..q.clone()
        },
        QueueRecord {
            size: 0,
            ..q.clone()
        },
        QueueRecord {
            size: 7,
            ..q.clone()
        },
        QueueRecord {
            size: 512,
            ..q.clone()
        },
        QueueRecord {
            used: 0x1000,
            ..q.clone()
        },
        QueueRecord {
            desc: u64::MAX - 15,
            ..q.clone()
        },
        QueueRecord {
            used: (16 << 20) - 4,
            ..q.clone()
        },
    ] {
        assert!(bad.validate(&memory).is_err());
    }
    // A snapshot before queue_enable retains incomplete guest address writes.
    assert!(
        QueueRecord {
            enabled: false,
            desc: 3,
            ..q
        }
        .validate(&memory)
        .is_ok()
    );
}

#[test]
fn used_ring_wrap_and_interrupt_suppression() {
    let memory = ram();
    let mut q = ring();
    q.next_used = u16::MAX;
    q.next_avail = u16::MAX;
    assert!(q.complete(&memory, 3, 512).unwrap());
    assert_eq!(q.next_used, 0);
    assert_eq!(q.next_avail, 0);
    assert_eq!(word(&memory, q.used + 2), 0);
    let mut entry = [0; 8];
    memory
        .read_slice(&mut entry, GuestAddress(q.used + 4 + 7 * 8))
        .unwrap();
    assert_eq!(u32::from_le_bytes(entry[0..4].try_into().unwrap()), 3);
    assert_eq!(u32::from_le_bytes(entry[4..8].try_into().unwrap()), 512);
    memory
        .write_slice(&1u16.to_le_bytes(), GuestAddress(q.avail))
        .unwrap();
    assert!(!q.complete(&memory, 1, 0).unwrap());
}

#[test]
fn feature_negotiation_and_monotone_status() {
    assert_eq!(next_status(0, 3, 0, VERSION_1), 3);
    assert_eq!(next_status(3, 11, 0, VERSION_1), 3);
    assert_eq!(next_status(3, 11, VERSION_1 | (1 << 34), VERSION_1), 3);
    assert_eq!(next_status(3, 11, VERSION_1, VERSION_1), 11);
    assert_eq!(next_status(11, 15, VERSION_1, VERSION_1), 15);
    assert_eq!(next_status(15, 3, VERSION_1, VERSION_1), 15);
    assert_eq!(next_status(3, 7, 0, VERSION_1), 3);
    assert_eq!(next_status(79, 0, VERSION_1, VERSION_1), 0);
}

fn standalone_console() -> PciDevice {
    PciDevice {
        allocation: Allocation {
            id: DeviceId::Console,
            bdf: Bdf {
                segment: 0,
                bus: 0,
                device: 1,
                function: 0,
            },
            bar: BarGrant {
                base: PCI32_START,
                size: BAR_SIZE,
            },
            gsi: Gsi(16),
        },
        state: PciRecord::new(PCI32_START, 2),
        backend: Backend::Console(Console::detached()),
        fault: None,
    }
}

#[test]
fn common_config_enable_freeze_reset_and_isr_ack() {
    let memory = ram();
    let mut device = standalone_console();
    device.mmio_write(20, &[3], &memory);
    device.mmio_write(8, &1u32.to_le_bytes(), &memory);
    device.mmio_write(12, &1u32.to_le_bytes(), &memory);
    device.mmio_write(20, &[11], &memory);
    assert_eq!(device.state.driver_features, VERSION_1);
    device.mmio_write(12, &0u32.to_le_bytes(), &memory);
    assert_eq!(device.state.driver_features, VERSION_1);
    device.mmio_write(24, &8u16.to_le_bytes(), &memory);
    device.mmio_write(32, &0x1000u64.to_le_bytes(), &memory);
    device.mmio_write(40, &0x2000u64.to_le_bytes(), &memory);
    device.mmio_write(48, &0x3000u64.to_le_bytes(), &memory);
    device.mmio_write(28, &1u16.to_le_bytes(), &memory);
    assert!(device.state.queues[0].enabled);
    device.mmio_write(32, &0x9000u64.to_le_bytes(), &memory);
    assert_eq!(device.state.queues[0].desc, 0x1000);
    assert!(!device.mmio_write(NOTIFY, &9u16.to_le_bytes(), &memory));
    assert!(!device.mmio_write(NOTIFY + 4, &0u16.to_le_bytes(), &memory));
    assert!(device.mmio_write(NOTIFY, &0u16.to_le_bytes(), &memory));
    device.fail("malicious queue");
    assert_eq!(device.state.status & NEEDS_RESET, NEEDS_RESET);
    let mut data = [0];
    device.mmio_read(ISR, &mut data);
    assert_eq!(data[0], 2);
    assert_eq!(device.state.isr, 0);
    device.state.command = 6;
    device.mmio_write(20, &[0], &memory);
    assert_eq!(device.state.status, 0);
    assert_eq!(device.state.command, 6);
    assert_eq!(device.state.bar, PCI32_START);
    assert!(!device.state.queues[0].enabled);
    assert!(device.fault.is_none());
}

#[test]
fn invalid_queue_enable_requires_reset_without_dma() {
    let memory = ram();
    let mut device = standalone_console();
    device.state.status = 11;
    device.state.driver_features = VERSION_1;
    device.mmio_write(32, &3u64.to_le_bytes(), &memory);
    device.mmio_write(28, &1u16.to_le_bytes(), &memory);
    assert_eq!(device.state.status & NEEDS_RESET, NEEDS_RESET);
    assert!(!device.state.queues[0].enabled);
}

#[test]
fn pci_capabilities_bar_probe_and_command_gating() {
    let mut device = standalone_console();
    let mut data = [0; 4];
    device.config_read(0, &mut data);
    assert_eq!(data, [0xf4, 0x1a, 0x43, 0x10]);
    device.config_write(16, &u32::MAX.to_le_bytes(), true);
    device.config_read(16, &mut data);
    assert_eq!(u32::from_le_bytes(data), 0xffff_c000);
    assert_eq!(device.state.bar, PCI32_START);
    device.config_write(16, &(PCI32_START as u32 + 0x8000).to_le_bytes(), true);
    assert_eq!(device.state.bar, PCI32_START + 0x8000);
    assert!(!mapped(&device.state, device.state.bar, 4));
    device.config_write(4, &0xffff_ffffu32.to_le_bytes(), true);
    assert_eq!(device.state.command, 0x406);
    assert!(mapped(&device.state, device.state.bar, 4));
    assert!(!mapped(&device.state, device.state.bar + BAR_SIZE - 1, 4));
    device.config_read(0x40, &mut data);
    assert_eq!(data, [9, 0x50, 16, 1]);
    device.config_read(0x60, &mut data);
    assert_eq!(u32::from_le_bytes(data), 4);
    device.config_read(60, &mut data);
    assert_eq!(&data[..2], &[16, 1]);
}

struct TempPath(PathBuf);

impl TempPath {
    fn new(suffix: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        Self(std::env::temp_dir().join(format!(
            "dragonball-device-{}-{}.{suffix}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        )))
    }
}

impl Drop for TempPath {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn disk(read_only: bool) -> (TempPath, Block) {
    let path = TempPath::new("raw");
    let file = OpenOptions::new()
        .create_new(true)
        .read(true)
        .write(true)
        .open(&path.0)
        .unwrap();
    file.set_len(4096).unwrap();
    file.write_all_at(&vec![0x5a; 512], 0).unwrap();
    let config = DiskConfig {
        id: "test-disk".into(),
        path: path.0.clone(),
        read_only,
        root: false,
    };
    (path, Block::open(&config, None).unwrap())
}

fn block_chain(memory: &GuestMemoryMmap, kind: u32, sector: u64, write: bool) -> Chain {
    let mut header = [0; 16];
    header[..4].copy_from_slice(&kind.to_le_bytes());
    header[8..].copy_from_slice(&sector.to_le_bytes());
    memory.write_slice(&header, GuestAddress(0x4000)).unwrap();
    memory.write_slice(&[0xff], GuestAddress(0x6000)).unwrap();
    Chain {
        head: 0,
        descriptors: vec![
            Descriptor {
                addr: 0x4000,
                len: 16,
                write: false,
            },
            Descriptor {
                addr: 0x5000,
                len: 512,
                write,
            },
            Descriptor {
                addr: 0x6000,
                len: 1,
                write: true,
            },
        ],
    }
}

#[test]
fn block_raw_read_write_flush_and_status_lengths() {
    let memory = ram();
    let (path, mut block) = disk(false);
    let chain = block_chain(&memory, 0, 0, true);
    assert_eq!(
        block.request(&memory, &chain, block.features()).unwrap(),
        513
    );
    assert_eq!(byte(&memory, 0x6000), 0);
    assert_eq!(byte(&memory, 0x5000), 0x5a);
    memory
        .write_slice(&vec![0x33; 512], GuestAddress(0x5000))
        .unwrap();
    let chain = block_chain(&memory, 1, 1, false);
    assert_eq!(block.request(&memory, &chain, block.features()).unwrap(), 1);
    let mut data = [0; 512];
    File::open(&path.0)
        .unwrap()
        .read_exact_at(&mut data, 512)
        .unwrap();
    assert!(data.iter().all(|b| *b == 0x33));
    let mut flush = block_chain(&memory, 4, 0, false);
    flush.descriptors.remove(1);
    assert_eq!(block.request(&memory, &flush, block.features()).unwrap(), 1);
    assert_eq!(byte(&memory, 0x6000), 0);
    block.request(&memory, &flush, VERSION_1).unwrap();
    assert_eq!(byte(&memory, 0x6000), 2);
}

#[test]
fn block_read_only_and_offset_overflow_never_modify_host() {
    let memory = ram();
    let (path, mut block) = disk(true);
    assert!(block.features() & block::F_RO != 0);
    memory
        .write_slice(&vec![0x99; 512], GuestAddress(0x5000))
        .unwrap();
    for sector in [0, 8, u64::MAX] {
        let chain = block_chain(&memory, 1, sector, false);
        assert_eq!(block.request(&memory, &chain, block.features()).unwrap(), 1);
        assert_eq!(byte(&memory, 0x6000), 1);
    }
    let file = File::open(&path.0).unwrap();
    assert_eq!(file.metadata().unwrap().len(), 4096);
    let mut data = [0; 512];
    file.read_exact_at(&mut data, 0).unwrap();
    assert!(data.iter().all(|b| *b == 0x5a));
}

#[test]
fn block_bad_directions_and_lengths_precede_backend_io() {
    let memory = ram();
    let (path, mut block) = disk(false);
    let original = block_chain(&memory, 1, 0, false);
    for index in [0, 1, 2] {
        let mut bad = Chain {
            head: original.head,
            descriptors: original.descriptors.clone(),
        };
        bad.descriptors[index].write = !bad.descriptors[index].write;
        assert!(block.request(&memory, &bad, block.features()).is_err());
    }
    let mut short = Chain {
        head: 0,
        descriptors: original.descriptors.clone(),
    };
    short.descriptors[0].len = 8;
    assert!(block.request(&memory, &short, block.features()).is_err());
    short.descriptors[0].len = 16;
    short.descriptors[2].len = 0;
    assert!(block.request(&memory, &short, block.features()).is_err());
    short.descriptors[2].len = 1;
    short.descriptors[1].len = 511;
    block.request(&memory, &short, block.features()).unwrap();
    assert_eq!(byte(&memory, 0x6000), 1);
    let mut data = [0; 512];
    File::open(&path.0)
        .unwrap()
        .read_exact_at(&mut data, 0)
        .unwrap();
    assert!(data.iter().all(|b| *b == 0x5a));
}

#[test]
fn console_direction_backpressure_and_receive_without_notify() {
    let memory = ram();
    let mut console = Console::detached();
    let rx = Chain {
        head: 0,
        descriptors: vec![Descriptor {
            addr: 0x5000,
            len: 32,
            write: true,
        }],
    };
    assert_eq!(console.receive(&memory, &rx).unwrap(), None);
    console.record.input.extend(b"hello");
    assert_eq!(console.receive(&memory, &rx).unwrap(), Some(5));
    assert_eq!(byte(&memory, 0x5000), b'h');
    let tx = Chain {
        head: 1,
        descriptors: vec![Descriptor {
            write: false,
            ..rx.descriptors[0]
        }],
    };
    assert_eq!(console.transmit(&memory, &tx).unwrap(), Some(0));
    assert!(console.receive(&memory, &tx).is_err());
    assert!(console.transmit(&memory, &rx).is_err());
    console.record.output.resize(console::BUFFER_LIMIT, 0);
    assert_eq!(console.transmit(&memory, &tx).unwrap(), None);
}

#[test]
fn console_unix_one_client_output_and_disconnect_reconnect() {
    let path = TempPath::new("sock");
    let mut console = Console::open(
        &ConsoleConfig::Unix(path.0.clone()),
        ConsoleRecord::default(),
    )
    .unwrap();
    let mut client = UnixStream::connect(&path.0).unwrap();
    client
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    client.write_all(b"input").unwrap();
    console.record.output.extend(b"output");
    wait_until(|| {
        console.poll_host().unwrap();
        console.record.input.len() == 5
    });
    assert_eq!(
        console.record.input.iter().copied().collect::<Vec<_>>(),
        b"input"
    );
    let mut data = [0; 6];
    client.read_exact(&mut data).unwrap();
    assert_eq!(&data, b"output");
    drop(client);
    console.poll_host().unwrap();
    let mut client = UnixStream::connect(&path.0).unwrap();
    client.write_all(b"again").unwrap();
    // A nonblocking pass may only observe the old client's EOF. Accept/read
    // the replacement on subsequent bounded passes, as the real worker does.
    wait_until(|| {
        console.poll_host().unwrap();
        console.record.input.len() == 10
    });
    assert_eq!(
        console.record.input.iter().copied().collect::<Vec<_>>(),
        b"inputagain"
    );
    console.stop().unwrap();
    assert!(!path.0.exists());
}

#[test]
fn console_unix_write_shutdown_preserves_output_and_full_close_reconnects() {
    let path = TempPath::new("sock");
    let mut console = Console::open(
        &ConsoleConfig::Unix(path.0.clone()),
        ConsoleRecord::default(),
    )
    .unwrap();
    let mut client = UnixStream::connect(&path.0).unwrap();
    client
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    console.poll_host().unwrap();

    client.shutdown(std::net::Shutdown::Write).unwrap();
    console.record.output.extend(b"console output");
    console.poll_host().unwrap();
    assert!(console.record.output.is_empty());
    let mut data = [0; 14];
    client.read_exact(&mut data).unwrap();
    assert_eq!(&data, b"console output");

    // RX EOF persists across idle passes, but the same client must retain TX.
    for _ in 0..3 {
        console.poll_host().unwrap();
    }
    console.record.output.extend(b"later response");
    console.poll_host().unwrap();
    assert!(console.record.output.is_empty());
    client.read_exact(&mut data).unwrap();
    assert_eq!(&data, b"later response");

    // Full close must release the slot even without pending output to probe TX.
    drop(client);
    console.poll_host().unwrap();
    let mut client = UnixStream::connect(&path.0).unwrap();
    client.write_all(b"reconnected").unwrap();
    console.poll_host().unwrap();
    assert_eq!(
        console.record.input.iter().copied().collect::<Vec<_>>(),
        b"reconnected"
    );
    console.stop().unwrap();
    assert!(!path.0.exists());
}

#[test]
fn recorded_allocations_replay_noncanonical_placements() {
    let mut device = standalone_console().allocation;
    device.bdf.device = 5;
    device.bar.base += 0x10000;
    let bars = [device.bar.base + 0x4000];
    assert!(validate_allocations(&[device.clone()], &bars).is_ok());
    let mut bad = device.clone();
    bad.gsi = Gsi(17);
    assert!(validate_allocations(&[bad], &bars).is_err());
    let mut other = device.clone();
    other.id = DeviceId::Block("disk".into());
    other.bdf.device = 9;
    assert!(validate_allocations(&[device, other], &[bars[0], bars[0]]).is_err());
}

fn spec(path: &TempPath) -> VmSpec {
    VmSpec {
        vcpus: std::num::NonZeroU32::new(1).unwrap(),
        ram: crate::memory::RamSize::from_mib(16).unwrap(),
        console: ConsoleConfig::Unix(path.0.clone()),
        boot: BootConfig {
            kernel: "/unused-in-device-tests".into(),
            cmdline: None,
            initrd: None,
        },
        disks: Vec::new(),
    }
}

fn realized_memory(vm: &VmFd, spec: &VmSpec) -> (AddressMap, crate::memory::GuestMemory) {
    use crate::memory::{Backing, GpaLedger, MapRequest, MemoryLayout, PhysBits};
    let map = AddressMap::plan(
        &MapRequest { boot_ram: spec.ram },
        PhysBits::new(36).unwrap(),
    )
    .unwrap();
    let layout = MemoryLayout::boot(&map);
    let memory = crate::memory::GuestMemory::realize(
        vm,
        map.clone(),
        GpaLedger::default(),
        &layout,
        &Backing::AnonymousPrivate,
    )
    .unwrap();
    (map, memory)
}

fn config_address(device: u8) -> u64 {
    ECAM_START + (u64::from(device) << 15)
}

fn activate(bus: &IoBus, device: u8, bar: u64, queue: &QueueRecord, index: u16) {
    bus.mmio_write(config_address(device) + 4, &6u16.to_le_bytes())
        .unwrap();
    bus.mmio_write(bar + 20, &[3]).unwrap();
    bus.mmio_write(bar + 8, &1u32.to_le_bytes()).unwrap();
    bus.mmio_write(bar + 12, &1u32.to_le_bytes()).unwrap();
    bus.mmio_write(bar + 20, &[11]).unwrap();
    bus.mmio_write(bar + 22, &index.to_le_bytes()).unwrap();
    bus.mmio_write(bar + 24, &queue.size.to_le_bytes()).unwrap();
    bus.mmio_write(bar + 32, &queue.desc.to_le_bytes()).unwrap();
    bus.mmio_write(bar + 40, &queue.avail.to_le_bytes())
        .unwrap();
    bus.mmio_write(bar + 48, &queue.used.to_le_bytes()).unwrap();
    bus.mmio_write(bar + 28, &1u16.to_le_bytes()).unwrap();
    bus.mmio_write(bar + 20, &[15]).unwrap();
}

fn wait_until(mut predicate: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(3);
    while !predicate() {
        assert!(
            Instant::now() < deadline,
            "device worker did not make progress"
        );
        std::thread::yield_now();
    }
}

#[test]
fn bus_ecam_legacy_bar_conflicts_and_platform_effects() {
    let path = TempPath::new("sock");
    let spec = spec(&path);
    let vm = Kvm::new().unwrap().create_vm().unwrap();
    vm.create_irq_chip().unwrap();
    let (map, memory) = realized_memory(&vm, &spec);
    let mut devices = Devices::new(&spec, &vm, memory.view(), &map).unwrap();
    let bus = devices.io_bus();
    let mut data = [0; 4];
    bus.mmio_read(config_address(1), &mut data).unwrap();
    assert_eq!(data, [0xf4, 0x1a, 0x43, 0x10]);
    bus.pio_write(0xcf8, &0x8000_0800u32.to_le_bytes()).unwrap();
    bus.pio_read(0xcfc, &mut data).unwrap();
    assert_eq!(data, [0xf4, 0x1a, 0x43, 0x10]);
    bus.mmio_write(config_address(1) + 16, &u32::MAX.to_le_bytes())
        .unwrap();
    bus.mmio_read(config_address(1) + 16, &mut data).unwrap();
    assert_eq!(u32::from_le_bytes(data), 0xffff_c000);
    bus.mmio_write(config_address(1) + 16, &0xffff_0000u32.to_le_bytes())
        .unwrap();
    // Invalid relocation cannot erase the original assignment.
    devices.pause().unwrap();
    assert_eq!(devices.record().unwrap().devices[0].pci.bar, PCI32_START);
    bus.mmio_write(
        config_address(1) + 16,
        &(PCI32_START as u32 + 0x8000).to_le_bytes(),
    )
    .unwrap();
    assert_eq!(
        devices.record().unwrap().devices[0].pci.bar,
        PCI32_START + 0x8000
    );
    let frozen = devices.record().unwrap();
    assert_eq!(frozen.version, 4);
    assert_eq!(frozen.platform.pm_event_port, 0x600);
    assert_eq!(frozen.platform.pm_control_port, 0x604);
    assert_eq!(frozen.platform.pm_timer_port, 0x608);
    assert_eq!(frozen.platform.pit_counter_port, 0x40);
    assert_eq!(frozen.platform.pit_control_port, 0x43);
    assert_eq!(frozen.platform.speaker_port, 0x61);
    assert_eq!(frozen.platform.pit_gsi, Gsi(0));
    for port in [0x40, 0x41, 0x42, 0x43, 0x61] {
        for len in [0, 2, 3, 4, 8] {
            let mut bytes = vec![0; len];
            bus.pio_read(port, &mut bytes).unwrap();
            assert!(bytes.iter().all(|byte| *byte == 0xff));
            bus.pio_write(port, &bytes).unwrap();
            assert_eq!(devices.record().unwrap().pit, frozen.pit);
        }
    }
    bus.pio_read(0x608, &mut data).unwrap();
    assert_eq!(u32::from_le_bytes(data), frozen.pm.ticks);
    bus.pio_write(0x608, &[0xff; 4]).unwrap();
    assert_eq!(devices.record().unwrap().pm, frozen.pm);
    bus.pio_write(0x600, &[0xff; 4]).unwrap();
    bus.pio_read(0x600, &mut data).unwrap();
    assert_eq!(data, [0, 0, 0xff, 0xff]);
    bus.pio_write(0x604, &[0]).unwrap();
    let mut control = [0; 2];
    bus.pio_read(0x604, &mut control).unwrap();
    assert_eq!(control, [1, 0]);
    bus.pio_write(0xcf9, &[6]).unwrap();
    let mut reset = [0];
    bus.pio_read(0xcf9, &mut reset).unwrap();
    assert_eq!(reset, [6]);
    assert_eq!(devices.record().unwrap().platform_state.reset_control, 6);
    assert_eq!(bus.take_effect().unwrap(), Some(BusEffect::Reset));
    bus.pio_write(0x64, &[0xfe]).unwrap();
    assert_eq!(bus.take_effect().unwrap(), Some(BusEffect::Reset));
    // A high-byte S5 write is just as effective as a word write.
    bus.pio_write(0x605, &[0x34]).unwrap();
    bus.pio_write(0xcf9, &[6]).unwrap();
    assert_eq!(devices.record().unwrap().pm.control, 0x3401);
    assert_eq!(
        devices.record().unwrap().platform_state.pending_effect,
        Some(BusEffect::PowerOff)
    );
    assert_eq!(bus.take_effect().unwrap(), Some(BusEffect::PowerOff));
    assert_eq!(bus.take_effect().unwrap(), None);
    bus.mmio_read(config_address(2), &mut data).unwrap();
    assert_eq!(data, [0xff; 4]);
}

#[test]
fn worker_rx_poll_pause_serialize_restore_and_owned_irq_fd() {
    let path = TempPath::new("sock");
    let spec = spec(&path);
    let vm = Kvm::new().unwrap().create_vm().unwrap();
    vm.create_irq_chip().unwrap();
    let (map, memory) = realized_memory(&vm, &spec);
    let mut devices = Devices::new(&spec, &vm, memory.view(), &map).unwrap();
    assert!(devices.record().is_err());
    let bus = devices.io_bus();
    let q = ring();
    let view = memory.view();
    let ram = view.memory();
    descriptor(&ram, q.desc, 0, 0x5000, 32, 2, 0);
    publish(&ram, &q, 0);
    activate(&bus, 1, PCI32_START, &q, 0);
    let mut client = UnixStream::connect(&path.0).unwrap();
    client.write_all(b"hello").unwrap();
    // No notify after input: the device must still fill an already posted RX buffer.
    wait_until(|| word(&ram, q.used + 2) == 1);
    assert_eq!(byte(&ram, 0x5000), b'h');
    let mut isr = [0];
    bus.mmio_read(PCI32_START + ISR, &mut isr).unwrap();
    assert_eq!(isr[0] & 1, 1);
    devices.pause().unwrap();
    let mut recorded = devices.record().unwrap();
    assert_eq!(recorded.devices[0].pci.queues[0].next_avail, 1);
    assert_eq!(recorded.devices[0].pci.queues[0].next_used, 1);
    client.write_all(b"paused").unwrap();
    // Direct processing admission remains closed; no host input is consumed while paused.
    assert!(
        matches!(&devices.record().unwrap().devices[0].backend, BackendRecord::Console(c) if c.input.is_empty())
    );
    recorded.devices[0].allocation.bdf.device = 5;
    recorded.devices[0].allocation.bar.base = PCI32_START + 0x10000;
    recorded.devices[0].pci.bar = PCI32_START + 0x14000;
    let encoded = serde_json::to_vec(&recorded).unwrap();
    let decoded: DevicesRecord = serde_json::from_slice(&encoded).unwrap();
    assert_eq!(recorded, decoded);
    drop(client);
    drop(bus);
    assert!(devices.stop().errors.is_empty());
    let mut restored = Devices::restore(&decoded, &spec, &vm, memory.view(), &map).unwrap();
    let restored_record = restored.record().unwrap();
    assert_eq!(restored_record, decoded);
    assert_eq!(restored_record.devices[0].allocation.bdf.device, 5);
    restored.resume().unwrap();
    restored.pause().unwrap();
    // The duplicate, rather than a pointer to VmFd, remains valid after the caller drops it.
    let lines = restored.local().bus.irq.clone();
    let allocation = restored.record().unwrap().devices[0].allocation.clone();
    drop(vm);
    lines.update(&allocation, true).unwrap();
    lines.update(&allocation, false).unwrap();
}

#[test]
fn irq_shared_wire_ack_does_not_clear_another_source() {
    let vm = Kvm::new().unwrap().create_vm().unwrap();
    vm.create_irq_chip().unwrap();
    let lines = IrqLines::new(&vm).unwrap();
    let mut a = standalone_console().allocation;
    let mut b = a.clone();
    b.bdf.device = 5;
    lines.update(&a, true).unwrap();
    lines.update(&b, true).unwrap();
    lines.update(&a, false).unwrap();
    assert_eq!(lock(&lines.sources).unwrap()[0], 1 << 5);
    a.bdf.device = 5;
    lines.update(&a, false).unwrap();
    assert_eq!(lock(&lines.sources).unwrap()[0], 0);
}

#[test]
fn snapshot_backing_file_requires_pause_and_tracks_identity_after_reordered_replay() -> Result<()> {
    let console_path = TempPath::new("sock");
    let (first_path, first) = disk(false);
    let (second_path, second) = disk(true);
    let second_file = OpenOptions::new().write(true).open(&second_path.0)?;
    second_file.write_all_at(&[0x22; 512], 0)?;
    drop((first, second));
    let mut spec = spec(&console_path);
    spec.disks = vec![
        DiskConfig {
            id: "first".into(),
            path: first_path.0.clone(),
            read_only: false,
            root: false,
        },
        DiskConfig {
            id: "second".into(),
            path: second_path.0.clone(),
            read_only: true,
            root: false,
        },
    ];
    let vm = Kvm::new()?.create_vm()?;
    vm.create_irq_chip()?;
    let (map, memory) = realized_memory(&vm, &spec);
    let mut devices = Devices::new(&spec, &vm, memory.view(), &map)?;
    assert!(devices.snapshot_file("first").is_err());
    devices.pause()?;
    let mut record = devices.record()?;
    record.devices.reverse();
    assert!(devices.stop().errors.is_empty());
    let mut restored = Devices::restore(&record, &spec, &vm, memory.view(), &map)?;
    assert_eq!(
        restored.record()?.devices[0].allocation.id,
        DeviceId::Block("second".into())
    );
    let replacement = TempPath::new("replacement.raw");
    let file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&replacement.0)?;
    file.set_len(4096)?;
    file.write_all_at(&[0x99; 512], 0)?;
    std::fs::rename(&replacement.0, &first_path.0)?;
    let mut first_copy = restored.snapshot_file("first")?;
    let mut data = [0; 512];
    first_copy.read_exact(&mut data)?;
    assert_eq!(data, [0x5a; 512]);
    restored.snapshot_file("second")?.read_exact(&mut data)?;
    assert_eq!(data, [0x22; 512]);
    File::open(&first_path.0)?.read_exact(&mut data)?;
    assert_eq!(data, [0x99; 512]);
    assert!(restored.snapshot_file("missing").is_err());
    restored.resume()?;
    assert!(restored.snapshot_file("first").is_err());
    restored.pause()?;
    Ok(())
}

#[test]
fn worker_block_read_used_irq_bar_overlap_and_device_fault_reset() {
    let path = TempPath::new("sock");
    let (disk_path, block) = disk(false);
    drop(block);
    let mut spec = spec(&path);
    spec.disks.push(DiskConfig {
        id: "test-disk".into(),
        path: disk_path.0.clone(),
        read_only: false,
        root: true,
    });
    let vm = Kvm::new().unwrap().create_vm().unwrap();
    vm.create_irq_chip().unwrap();
    let (map, memory) = realized_memory(&vm, &spec);
    let mut devices = Devices::new(&spec, &vm, memory.view(), &map).unwrap();
    let bus = devices.io_bus();
    let bar = PCI32_START + BAR_SIZE;
    // Reject even an aligned BAR if it aliases another device's BAR.
    bus.mmio_write(config_address(2) + 16, &(PCI32_START as u32).to_le_bytes())
        .unwrap();
    let mut value = [0; 4];
    bus.mmio_read(config_address(2) + 16, &mut value).unwrap();
    assert_eq!(u32::from_le_bytes(value) as u64, bar);
    let view = memory.view();
    let ram = view.memory();
    let q = ring();
    block_chain(&ram, 0, 0, true);
    descriptor(&ram, q.desc, 0, 0x4000, 16, 1, 1);
    descriptor(&ram, q.desc, 1, 0x5000, 512, 3, 2);
    descriptor(&ram, q.desc, 2, 0x6000, 1, 2, 0);
    publish(&ram, &q, 0);
    activate(&bus, 2, bar, &q, 0);
    wait_until(|| word(&ram, q.used + 2) == 1);
    assert_eq!(byte(&ram, 0x5000), 0x5a);
    assert_eq!(byte(&ram, 0x6000), 0);
    let mut isr = [0];
    bus.mmio_read(bar + ISR, &mut isr).unwrap();
    assert_eq!(isr[0], 1);
    assert_eq!(lock(&devices.local().bus.irq.sources).unwrap()[1], 0);
    // A cyclic descriptor fails only this device and does not publish an invalid used entry.
    devices.pause().unwrap();
    descriptor(&ram, q.desc, 3, 0x5000, 512, 1, 3);
    let next = QueueRecord { next_avail: 1, ..q };
    publish(&ram, &next, 3);
    devices.resume().unwrap();
    wait_until(|| {
        let mut status = [0];
        bus.mmio_read(bar + 20, &mut status).unwrap();
        status[0] & NEEDS_RESET != 0
    });
    assert_eq!(word(&ram, next.used + 2), 1);
    bus.mmio_write(bar + 20, &[0]).unwrap();
    devices.pause().unwrap();
    let record = devices.record().unwrap();
    assert_eq!(record.devices[1].pci.status, 0);
    assert!(!record.devices[1].pci.queues[0].enabled);
    assert!(record.devices[1].fault.is_none());
    assert_eq!(record.devices[0].pci.status, 0);
}

#[test]
fn pause_drop_with_unread_socket_output_and_stalled_rx_is_bounded() {
    let path = TempPath::new("sock");
    let spec = spec(&path);
    let vm = Kvm::new().unwrap().create_vm().unwrap();
    vm.create_irq_chip().unwrap();
    let (map, memory) = realized_memory(&vm, &spec);
    let mut devices = Devices::new(&spec, &vm, memory.view(), &map).unwrap();
    let client = UnixStream::connect(&path.0).unwrap();
    let view = memory.view();
    let ram = view.memory();
    let q = ring();
    descriptor(&ram, q.desc, 0, 0x100000, 1 << 20, 0, 0);
    publish(&ram, &q, 0);
    activate(&devices.local().bus, 1, PCI32_START, &q, 1);
    wait_until(|| word(&ram, q.used + 2) == 1);
    let start = Instant::now();
    devices.pause().unwrap();
    let recorded = devices.record().unwrap();
    assert!(
        matches!(&recorded.devices[0].backend, BackendRecord::Console(c) if c.output.len() <= console::BUFFER_LIMIT)
    );
    assert!(devices.stop().errors.is_empty());
    assert!(start.elapsed() < Duration::from_secs(2));
    drop(client);
    assert!(!path.0.exists());
}

#[test]
fn deterministic_plan_tracks_device_identity_not_static_slots() {
    let path = TempPath::new("sock");
    let mut spec = spec(&path);
    spec.disks.push(DiskConfig {
        id: "b".into(),
        path: "/b".into(),
        read_only: false,
        root: false,
    });
    spec.disks.push(DiskConfig {
        id: "a".into(),
        path: "/a".into(),
        read_only: true,
        root: true,
    });
    let allocations = plan(&spec).unwrap();
    assert_eq!(allocations, plan(&spec).unwrap());
    assert_eq!(allocations[1].id, DeviceId::Block("b".into()));
    assert_eq!(allocations[2].gsi, Gsi(18));
    validate_allocations(
        &allocations,
        &allocations.iter().map(|a| a.bar.base).collect::<Vec<_>>(),
    )
    .unwrap();
    spec.disks[1].id = "b".into();
    assert!(plan(&spec).is_err());
}

#[test]
fn console_stdio_open_does_not_change_inherited_descriptor_flags() {
    // SAFETY: F_GETFL reads flags from the process's existing standard descriptors.
    let before_in = unsafe { libc::fcntl(0, libc::F_GETFL) };
    let before_out = unsafe { libc::fcntl(1, libc::F_GETFL) };
    let console = Console::open(&ConsoleConfig::Stdio, ConsoleRecord::default()).unwrap();
    // SAFETY: same live standard descriptors; no ownership transfer or mutation.
    assert_eq!(unsafe { libc::fcntl(0, libc::F_GETFL) }, before_in);
    // SAFETY: same live standard descriptors; no ownership transfer or mutation.
    assert_eq!(unsafe { libc::fcntl(1, libc::F_GETFL) }, before_out);
    console.stop().unwrap();
}

#[test]
fn restore_rejects_backend_identity_and_resource_corruption() {
    let path = TempPath::new("sock");
    let (disk_path, block) = disk(false);
    drop(block);
    let mut spec = spec(&path);
    spec.disks.push(DiskConfig {
        id: "test-disk".into(),
        path: disk_path.0.clone(),
        read_only: false,
        root: false,
    });
    let vm = Kvm::new().unwrap().create_vm().unwrap();
    vm.create_irq_chip().unwrap();
    let (map, memory) = realized_memory(&vm, &spec);
    let mut devices = Devices::new(&spec, &vm, memory.view(), &map).unwrap();
    devices.pause().unwrap();
    let original = devices.record().unwrap();
    assert!(devices.stop().errors.is_empty());
    for case in 0..11 {
        let mut bad = original.clone();
        match case {
            0 => bad.version = original.version + 1,
            1 => bad.devices[1].allocation.bar.base = bad.devices[0].allocation.bar.base,
            2 => bad.devices[1].pci.bar = bad.devices[0].pci.bar,
            3 => bad.devices[1].allocation.gsi = Gsi(23),
            4 => bad.devices[1].allocation.id = DeviceId::Block("other".into()),
            5 => {
                if let BackendRecord::Block(b) = &mut bad.devices[1].backend {
                    b.capacity_sectors += 1;
                }
            }
            6 => {
                if let BackendRecord::Block(b) = &mut bad.devices[1].backend {
                    b.read_only = true;
                }
            }
            7 => bad.platform.pm_event_port += 4,
            8 => bad.platform.pm_timer_port += 4,
            9 => bad.pm.control = 0,
            10 => bad.pm.tick_remainder = 1_000_000_000,
            _ => unreachable!(),
        }
        assert!(Devices::restore(&bad, &spec, &vm, memory.view(), &map).is_err());
        assert!(!path.0.exists(), "failed realization leaked console socket");
    }
    // A previous failed replay must not leak a worker, socket, or shared interrupt line.
    let restored = Devices::restore(&original, &spec, &vm, memory.view(), &map).unwrap();
    assert_eq!(restored.record().unwrap(), original);
}

#[test]
fn flush_failure_still_quiesces_every_worker_and_late_resume_failure_is_atomic() {
    let path = TempPath::new("sock");
    let (disk_path, block) = disk(false);
    drop(block);
    let mut spec = spec(&path);
    spec.disks.push(DiskConfig {
        id: "test-disk".into(),
        path: disk_path.0.clone(),
        read_only: false,
        root: false,
    });
    let vm = Kvm::new().unwrap().create_vm().unwrap();
    vm.create_irq_chip().unwrap();
    let (map, memory) = realized_memory(&vm, &spec);
    let mut devices = Devices::new(&spec, &vm, memory.view(), &map).unwrap();
    devices.flush_failure = Some(DeviceId::Block("test-disk".into()));
    assert!(
        devices
            .pause()
            .unwrap_err()
            .to_string()
            .contains("flush failure")
    );
    for worker in &devices.local().workers {
        assert_eq!(*lock(&worker.control.state).unwrap(), RunState::Paused);
        drop(lock(&worker.device).unwrap());
    }
    let frozen = lock(&devices.local().bus.pm)
        .unwrap()
        .paused_record()
        .unwrap();
    assert!(
        devices.record().is_err(),
        "snapshot must retry the failed flush"
    );

    let bus = devices.io_bus();
    let view = memory.view();
    let ram = view.memory();
    let q = ring();
    descriptor(&ram, q.desc, 0, 0x5000, 32, 2, 0);
    publish(&ram, &q, 0);
    activate(&bus, 1, PCI32_START, &q, 0);
    let mut client = UnixStream::connect(&path.0).unwrap();
    client.write_all(b"must stay paused").unwrap();
    devices.flush_failure = None;
    let recorded = devices.record().unwrap();
    assert_eq!(recorded.pm, frozen);
    assert_eq!(recorded.devices[0].pci.queues[0].next_used, 0);
    assert_eq!(word(&ram, q.used + 2), 0);

    // The last worker fails preflight after the console has already passed.
    // The console must not consume input/DMA, and the timer must not thaw.
    devices.exit_worker_for_test(1);
    assert!(
        devices
            .resume()
            .unwrap_err()
            .to_string()
            .contains("worker has exited")
    );
    for worker in &devices.local().workers {
        assert_eq!(*lock(&worker.control.state).unwrap(), RunState::Paused);
    }
    assert_eq!(devices.record().unwrap(), recorded);
    assert_eq!(word(&ram, q.used + 2), 0);
}

#[test]
fn poisoned_first_worker_does_not_bypass_later_worker_barriers() {
    let path = TempPath::new("sock");
    let (disk_path, block) = disk(false);
    drop(block);
    let mut spec = spec(&path);
    spec.disks.push(DiskConfig {
        id: "test-disk".into(),
        path: disk_path.0.clone(),
        read_only: false,
        root: false,
    });
    let vm = Kvm::new().unwrap().create_vm().unwrap();
    vm.create_irq_chip().unwrap();
    let (map, memory) = realized_memory(&vm, &spec);
    let mut devices = Devices::new(&spec, &vm, memory.view(), &map).unwrap();
    let device = devices.local().workers[0].device.clone();
    assert!(
        std::panic::catch_unwind(|| {
            let _guard = device.lock().unwrap();
            panic!("injected device poison");
        })
        .is_err()
    );
    assert!(devices.pause().is_err());
    for worker in &devices.local().workers {
        assert_eq!(*lock(&worker.control.state).unwrap(), RunState::Paused);
        drop(worker.device.lock().unwrap_or_else(|e| e.into_inner()));
    }
    assert!(
        lock(&devices.local().bus.pm)
            .unwrap()
            .paused_record()
            .is_ok()
    );
    assert!(
        devices.record().is_err(),
        "poisoned state must not be serialized"
    );
    assert!(devices.resume().is_err());
    assert_eq!(
        *lock(&devices.local().workers[1].control.state).unwrap(),
        RunState::Paused
    );
}

fn pit_fixture(
    path: &TempPath,
) -> (
    crate::vcpu::tests::TimerGuest,
    AddressMap,
    crate::memory::GuestMemory,
) {
    let mut guest = crate::vcpu::tests::TimerGuest::without_kernel_pit().unwrap();
    assert!(guest.vm.get_pit2().is_err());
    let mut code = vec![0; 0x20000];
    guest.memory.read_slice(&mut code, GuestAddress(0)).unwrap();
    unsafe {
        guest
            .vm
            .set_user_memory_region(kvm_bindings::kvm_userspace_memory_region {
                slot: 0,
                ..Default::default()
            })
            .unwrap();
    }
    let (map, memory) = realized_memory(&guest.vm, &spec(path));
    guest.memory = (*memory.view().memory()).clone();
    guest.memory.write_slice(&code, GuestAddress(0)).unwrap();
    let mut chip = kvm_bindings::kvm_irqchip {
        chip_id: kvm_bindings::KVM_IRQCHIP_IOAPIC,
        ..Default::default()
    };
    guest.vm.get_irqchip(&mut chip).unwrap();
    unsafe {
        chip.chip.ioapic.redirtbl[0].bits = 0x41 | (1 << 15);
    }
    guest.vm.set_irqchip(&chip).unwrap();
    (guest, map, memory)
}

fn program_pit(guest: &mut crate::vcpu::tests::TimerGuest, bus: &IoBus, mode: u8, count: u16) {
    let [low, high] = count.to_le_bytes();
    guest
        .memory
        .write_slice(
            &[
                0xb0,
                0x30 | (mode << 1),
                0xe6,
                0x43,
                0xb0,
                low,
                0xe6,
                0x40,
                0xb0,
                high,
                0xe6,
                0x40,
                0xe9,
                0xef,
                0xfa,
                0xff,
                0xff,
            ],
            GuestAddress(0x500),
        )
        .unwrap();
    let mut regs = guest.fd.get_regs().unwrap();
    regs.rip = 0x500;
    guest.fd.set_regs(&regs).unwrap();
    for port in [0x43, 0x40, 0x40] {
        match guest.fd.run().unwrap() {
            kvm_ioctls::VcpuExit::IoOut(actual, data) => {
                assert_eq!(actual, port);
                bus.pio_write(actual, data).unwrap();
            }
            other => panic!("unexpected PIT programming exit: {other:?}"),
        }
        guest.fd.set_kvm_immediate_exit(1);
        assert_eq!(guest.fd.run().unwrap_err().errno(), libc::EINTR);
        guest.fd.set_kvm_immediate_exit(0);
    }
}

fn visible_pit(guest: &crate::vcpu::tests::TimerGuest) -> bool {
    let lapic = guest.fd.get_lapic().unwrap();
    [0x120, 0x220].into_iter().any(|offset| {
        u32::from_le_bytes(std::array::from_fn(|i| lapic.regs[offset + i] as u8)) & 2 != 0
    })
}

fn pit_chips(guest: &crate::vcpu::tests::TimerGuest) -> Vec<kvm_bindings::kvm_irqchip> {
    [
        kvm_bindings::KVM_IRQCHIP_PIC_MASTER,
        kvm_bindings::KVM_IRQCHIP_PIC_SLAVE,
        kvm_bindings::KVM_IRQCHIP_IOAPIC,
    ]
    .into_iter()
    .map(|chip_id| {
        let mut chip = kvm_bindings::kvm_irqchip {
            chip_id,
            ..Default::default()
        };
        guest.vm.get_irqchip(&mut chip).unwrap();
        chip
    })
    .collect()
}

#[test]
fn kvm_worker_pio_batches_preserve_pit_item_width_and_order() {
    use crate::lifecycle::{GuestExitEvent, VcpuId, VcpuReport};
    use crate::vcpu::{IoExit, VcpuHandle};

    for (instruction, count, write) in [
        (&[0xf3, 0x6c][..], 2, false),
        (&[0x66, 0xf3, 0x6d][..], 1, false),
        (&[0xf3, 0x6e][..], 2, true),
    ] {
        let path = TempPath::new("sock");
        let (mut guest, map, memory) = pit_fixture(&path);
        let mut devices = Devices::new(&spec(&path), &guest.vm, memory.view(), &map).unwrap();
        devices.pause().unwrap();
        let bus = devices.io_bus();
        program_pit(&mut guest, &bus, 0, 0x1234);
        bus.pio_write(0x61, &[0]).unwrap();
        bus.pio_write(0x43, &[0xb0]).unwrap();
        if !write {
            bus.pio_write(0x42, &[0x34]).unwrap();
            bus.pio_write(0x42, &[0x12]).unwrap();
            bus.pio_write(0x43, &[0x80]).unwrap();
            assert_eq!(
                devices.record().unwrap().pit.channels[2].count_latch,
                Some(pit::CountLatch::Word(0x1234))
            );
        }
        let mut code = vec![0xfc];
        code.extend_from_slice(instruction);
        code.extend_from_slice(&[0x89, 0x0d, 0x10, 0x60, 0, 0]);
        code.extend_from_slice(&[0x89, if write { 0x35 } else { 0x3d }, 0x14, 0x60, 0, 0]);
        code.extend_from_slice(&[0xe6, 0x80]);
        guest.memory.write_slice(&code, GuestAddress(0)).unwrap();
        guest
            .memory
            .write_slice(
                if write {
                    &[0x34, 0x12, 0xa5, 0xa5]
                } else {
                    &[0xa5; 4]
                },
                GuestAddress(0x6000),
            )
            .unwrap();
        let mut regs = guest.fd.get_regs().unwrap();
        regs.rip = 0;
        regs.rcx = count;
        regs.rdx = 0x42;
        regs.rdi = 0x6000;
        regs.rsi = 0x6000;
        guest.fd.set_regs(&regs).unwrap();
        let (reports, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let (done, completion) = std::sync::mpsc::channel();
        let mut items = Vec::new();
        let handle = VcpuHandle::spawn(VcpuId(0), guest.fd, guest.caps, reports, move |exit| {
            match exit {
                IoExit::PioRead(0x42, data) => {
                    bus.pio_read(0x42, data)?;
                    items.push(data.to_vec());
                }
                IoExit::PioWrite(0x42, data) => {
                    bus.pio_write(0x42, data)?;
                    items.push(data.to_vec());
                }
                IoExit::PioWrite(0x80, _) => {
                    done.send(std::mem::take(&mut items))?;
                    return Ok(Some(GuestExitEvent::PowerOff));
                }
                _ => anyhow::bail!("unexpected PIO batch guest exit"),
            }
            Ok(None)
        })
        .unwrap();
        handle.run();
        let items = completion.recv_timeout(Duration::from_secs(5)).unwrap();
        handle.join().unwrap();
        assert_eq!(
            rx.try_recv().unwrap(),
            (VcpuId(0), VcpuReport::Event(GuestExitEvent::PowerOff))
        );
        assert_eq!(rx.try_recv().unwrap(), (VcpuId(0), VcpuReport::Exited));
        let expected = if count == 2 { [0x34, 0x12] } else { [0xff; 2] };
        assert_eq!(
            items,
            if count == 2 {
                vec![vec![0x34], vec![0x12]]
            } else {
                vec![vec![0xff; 2]]
            }
        );
        let mut actual = [0; 4];
        memory
            .view()
            .memory()
            .read_slice(&mut actual, GuestAddress(0x6000))
            .unwrap();
        assert_eq!(actual, [expected[0], expected[1], 0xa5, 0xa5]);
        assert_eq!(
            memory
                .view()
                .memory()
                .read_obj::<u32>(GuestAddress(0x6010))
                .unwrap(),
            0
        );
        assert_eq!(
            memory
                .view()
                .memory()
                .read_obj::<u32>(GuestAddress(0x6014))
                .unwrap(),
            0x6002
        );
        let channel = devices.record().unwrap().pit.channels[2].clone();
        assert_eq!(channel.access, pit::Access::Word);
        assert_eq!(channel.gate, pit::Gate::Low);
        assert_eq!(
            channel.count,
            pit::CountState::Loaded(pit::Counter::Armed {
                reload: 0x1234,
                phase: 0
            })
        );
        assert_eq!(
            channel.count_latch,
            if count == 1 {
                Some(pit::CountLatch::Word(0x1234))
            } else {
                None
            }
        );
        assert_eq!(channel.read_phase, pit::ReadPhase::First);
    }
}

#[test]
fn userspace_pit_one_shot_snapshot_before_and_after_completion_never_refires() {
    let source_path = TempPath::new("sock");
    let (mut source, map, memory) = pit_fixture(&source_path);
    let mut devices = Devices::new(&spec(&source_path), &source.vm, memory.view(), &map).unwrap();
    devices.pause().unwrap();
    program_pit(&mut source, &devices.io_bus(), 0, 60_000);
    let saved = devices.record().unwrap();
    assert!(matches!(
        saved.pit.channels[0].count,
        pit::CountState::Loaded(pit::Counter::Armed { phase: 0, .. })
    ));
    assert!(!visible_pit(&source));
    let record = source.record().unwrap();
    let chips = pit_chips(&source);
    let restore_path = TempPath::new("sock");
    let (mut restored, restore_map, restore_memory) = pit_fixture(&restore_path);
    source.copy_ram(&restored).unwrap();
    let _timer = record.restore(&restored.fd, &restored.caps).unwrap();
    for chip in &chips {
        restored.vm.set_irqchip(chip).unwrap();
    }
    let mut replay = Devices::restore(
        &saved,
        &spec(&restore_path),
        &restored.vm,
        restore_memory.view(),
        &restore_map,
    )
    .unwrap();
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(replay.record().unwrap(), saved);
    assert!(!visible_pit(&restored));
    replay.resume().unwrap();
    restored.run_until(0x41, 1).unwrap();
    while restored.step().unwrap() != 0x80 {}
    replay.pause().unwrap();
    assert_eq!(restored.count(0x41).unwrap(), 1);
    assert!(!visible_pit(&restored));
    let completed = replay.record().unwrap();
    assert!(matches!(
        completed.pit.channels[0].count,
        pit::CountState::Loaded(pit::Counter::Elapsed { .. })
    ));
    assert_eq!(completed.pit.publication, pit::Publication::Idle);
    let after_path = TempPath::new("sock");
    let (mut after, after_map, after_memory) = pit_fixture(&after_path);
    restored.copy_ram(&after).unwrap();
    let _timer = restored
        .record()
        .unwrap()
        .restore(&after.fd, &after.caps)
        .unwrap();
    for chip in pit_chips(&restored) {
        after.vm.set_irqchip(&chip).unwrap();
    }
    let mut after_devices = Devices::restore(
        &completed,
        &spec(&after_path),
        &after.vm,
        after_memory.view(),
        &after_map,
    )
    .unwrap();
    std::thread::sleep(Duration::from_millis(80));
    assert_eq!(after_devices.record().unwrap(), completed);
    after_devices.resume().unwrap();
    let until = Instant::now() + Duration::from_millis(100);
    while Instant::now() < until {
        after.step().unwrap();
    }
    assert_eq!(after.count(0x41).unwrap(), 1);
    assert!(!visible_pit(&after));
    after_devices.pause().unwrap();
}

#[test]
fn userspace_pit_quiescence_pending_irq_eoi_and_periodic_snapshot_progress() {
    for mode in [2, 3] {
        let source_path = TempPath::new("sock");
        let (mut source, map, memory) = pit_fixture(&source_path);
        let mut devices =
            Devices::new(&spec(&source_path), &source.vm, memory.view(), &map).unwrap();
        devices.pause().unwrap();
        program_pit(&mut source, &devices.io_bus(), mode, 20_000);
        devices.resume().unwrap();
        wait_until(|| visible_pit(&source));
        devices.pause().unwrap();
        let saved = devices.record().unwrap();
        assert_eq!(saved.pit.publication, pit::Publication::Idle);
        let record = source.record().unwrap();
        let chips = pit_chips(&source);
        for _ in 0..3 {
            std::thread::sleep(Duration::from_millis(60));
            devices.pause().unwrap();
            assert_eq!(devices.record().unwrap(), saved);
            assert_eq!(
                serde_json::to_vec(&pit_chips(&source)).unwrap(),
                serde_json::to_vec(&chips).unwrap()
            );
        }
        let restored_path = TempPath::new("sock");
        let (mut restored, restored_map, restored_memory) = pit_fixture(&restored_path);
        source.copy_ram(&restored).unwrap();
        let _timer = record.restore(&restored.fd, &restored.caps).unwrap();
        for chip in &chips {
            restored.vm.set_irqchip(chip).unwrap();
        }
        let encoded = serde_json::to_vec(&saved).unwrap();
        let saved: DevicesRecord = serde_json::from_slice(&encoded).unwrap();
        let mut replay = Devices::restore(
            &saved,
            &spec(&restored_path),
            &restored.vm,
            restored_memory.view(),
            &restored_map,
        )
        .unwrap();
        std::thread::sleep(Duration::from_millis(80));
        assert!(visible_pit(&restored));
        assert_eq!(replay.record().unwrap(), saved);
        restored.run_until(0x41, 1).unwrap();
        while restored.step().unwrap() != 0x80 {}
        assert!(!visible_pit(&restored));
        let chip = pit_chips(&restored).pop().unwrap();
        assert_eq!(unsafe { chip.chip.ioapic.redirtbl[0].bits & (1 << 14) }, 0);
        replay.resume().unwrap();
        restored.run_until(0x41, 3).unwrap();
        replay.pause().unwrap();
        assert_eq!(restored.count(0x41).unwrap(), 3);
    }
}

#[test]
fn userspace_pit_completed_one_shot_restores_pending_irq_exactly_once() {
    let path = TempPath::new("sock");
    let (mut source, map, memory) = pit_fixture(&path);
    let mut devices = Devices::new(&spec(&path), &source.vm, memory.view(), &map).unwrap();
    devices.pause().unwrap();
    program_pit(&mut source, &devices.io_bus(), 0, 60_000);
    devices.resume().unwrap();
    wait_until(|| visible_pit(&source));
    devices.pause().unwrap();
    let saved = devices.record().unwrap();
    assert!(matches!(
        saved.pit.channels[0].count,
        pit::CountState::Loaded(pit::Counter::Elapsed { .. })
    ));
    assert_eq!(saved.pit.publication, pit::Publication::Idle);
    let record = source.record().unwrap();
    let chips = pit_chips(&source);
    let restored_path = TempPath::new("sock");
    let (mut restored, restored_map, restored_memory) = pit_fixture(&restored_path);
    source.copy_ram(&restored).unwrap();
    let _timer = record.restore(&restored.fd, &restored.caps).unwrap();
    for chip in &chips {
        restored.vm.set_irqchip(chip).unwrap();
    }
    let mut replay = Devices::restore(
        &saved,
        &spec(&restored_path),
        &restored.vm,
        restored_memory.view(),
        &restored_map,
    )
    .unwrap();
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(replay.record().unwrap(), saved);
    assert!(visible_pit(&restored));
    restored.run_until(0x41, 1).unwrap();
    while restored.step().unwrap() != 0x80 {}
    assert!(!visible_pit(&restored));
    replay.resume().unwrap();
    let until = Instant::now() + Duration::from_millis(100);
    while Instant::now() < until {
        restored.step().unwrap();
    }
    assert_eq!(restored.count(0x41).unwrap(), 1);
    assert!(!visible_pit(&restored));
    replay.pause().unwrap();
}

#[test]
fn pit_worker_exit_poison_and_drop_preserve_all_device_barriers() {
    for poison in [false, true] {
        let path = TempPath::new("sock");
        let vm = Kvm::new().unwrap().create_vm().unwrap();
        vm.create_irq_chip().unwrap();
        let (map, memory) = realized_memory(&vm, &spec(&path));
        let mut devices = Devices::new(&spec(&path), &vm, memory.view(), &map).unwrap();
        devices.pause().unwrap();
        if poison {
            let pit = devices.local().pit.device.clone();
            assert!(
                std::panic::catch_unwind(|| {
                    let _guard = pit.lock().unwrap();
                    panic!("injected PIT poison");
                })
                .is_err()
            );
            assert!(devices.pause().is_err());
            assert!(devices.record().is_err());
        } else {
            *lock(&devices.local().pit.control.state).unwrap() = RunState::Stopping;
            devices.local().pit.control.wake.notify_all();
            devices
                .local_mut()
                .pit
                .thread
                .take()
                .unwrap()
                .join()
                .unwrap();
            *lock(&devices.local().pit.control.state).unwrap() = RunState::Paused;
        }
        assert!(devices.resume().is_err());
        for worker in &devices.local().workers {
            assert_eq!(*lock(&worker.control.state).unwrap(), RunState::Paused);
        }
        assert!(
            lock(&devices.local().bus.pm)
                .unwrap()
                .paused_record()
                .is_ok()
        );
        let start = Instant::now();
        let stopped = devices.stop();
        assert_eq!(stopped.errors.iter().any(|(id, _)| id == "pit"), poison);
        assert!(start.elapsed() < Duration::from_secs(1));
        assert!(!path.0.exists());
    }
}

#[test]
fn active_snapshot_queue_and_feature_corruption_rejected() {
    let memory = ram();
    let mut device = standalone_console();
    device.state.status = FEATURES_OK | DRIVER_OK;
    assert!(
        device
            .state
            .validate(2, device.features(), &memory)
            .is_err()
    );
    device.state.status = 15;
    device.state.driver_features = VERSION_1;
    device.state.queues[0] = ring();
    assert!(device.state.validate(2, device.features(), &memory).is_ok());
    device.state.queues[0].used = u64::MAX;
    assert!(
        device
            .state
            .validate(2, device.features(), &memory)
            .is_err()
    );
}

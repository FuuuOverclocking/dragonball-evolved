//! The PCI host bridge: gives the guest access to the functions behind it, and has KVM deliver their
//! interrupts.

use std::collections::BTreeMap;
use std::io;
use std::os::fd::{AsRawFd, BorrowedFd};

use logger::warn;
use pci::{BarIndex, BusFullError, BusMismatchError, BusState, Ecam, Function, RootBus};
use primitive::{Bdf, FunctionPath, Gpa, GpaRange, Gsi, IdLedger, IdLedgerError, MsiMessage};
use rustix::event::{self, PollFd, PollFlags, Timespec};
use serde::{Deserialize, Serialize};
use vmm_sys_util::eventfd::{EFD_NONBLOCK, EventFd};

use crate::devices::doorbells;
use crate::devices::msi_routes::MsiRoutes;
use crate::kvm::{FIRST_MSI_GSI, KvmVm, LAST_MSI_GSI};

/// MSI-X vector of a function.
type Vector = (FunctionPath, u16);

/// Part of a BAR of a function.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct BarTarget {
    pub path: FunctionPath,
    pub bar: BarIndex,
    pub offset: u64,
}

/// Where to put a function.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Placement {
    /// On bus 0, as part of the root complex.
    #[default]
    RootBus,
    /// Behind a root port of its own.
    BehindPort,
}

/// Error returned when a function cannot be added.
#[derive(Debug, thiserror::Error)]
pub(crate) enum AddFunctionError {
    #[error(transparent)]
    BusFull(#[from] BusFullError),
    #[error("allocate a GSI: {0}")]
    Gsi(#[from] IdLedgerError<Gsi>),
    #[error("create an interrupt eventfd: {0}")]
    EventFd(#[from] io::Error),
}

/// What the guest knows of the functions and their interrupts. Which GSIs these have is not part of
/// that, and neither is what KVM was told, which follows from the registers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PciState {
    bus: BusState,
    /// Interrupts that were raised, but the guest does not accept right now.
    pending: Vec<Vector>,
}

pub(crate) struct PciHost {
    ecam: Ecam,
    /// Addresses the bridge passes on to the bus.
    mmio32: GpaRange,
    bus: RootBus,
    gsis: IdLedger<Gsi, Vector>,
    /// A device signals an interrupt here, whether or not the guest accepts it right now.
    interrupts: BTreeMap<Gsi, EventFd>,
    routes: MsiRoutes,
    /// Writes here only need to signal, which KVM can do without an exit.
    doorbells: BTreeMap<BarTarget, EventFd>,
    /// The doorbells KVM answers. A write to any other reaches the device by the slow path.
    kvm_doorbells: BTreeMap<Gpa, BarTarget>,
}

impl PciHost {
    pub(crate) fn new(ecam: Ecam, mmio32: GpaRange) -> Self {
        Self {
            ecam,
            mmio32,
            bus: RootBus::new(),
            gsis: IdLedger::new(),
            interrupts: BTreeMap::new(),
            routes: MsiRoutes::default(),
            doorbells: BTreeMap::new(),
            kvm_doorbells: BTreeMap::new(),
        }
    }

    /// Adds `function` at `placement`. Returns where that is, and an eventfd for each MSI-X vector
    /// on which its device signals interrupts.
    pub(crate) fn add_function(
        &mut self,
        function: Function,
        placement: Placement,
    ) -> Result<(FunctionPath, Vec<EventFd>), AddFunctionError> {
        let vectors = function.msix_vectors();
        let mut bus = self.bus.clone();
        let path = match placement {
            Placement::RootBus => bus.add(function),
            Placement::BehindPort => bus.add_behind_port(function),
        }?;

        let mut gsis = self.gsis.clone();
        let mut signals = Vec::new();
        let mut interrupts = Vec::new();
        for vector in (0..vectors).map(|index| (path, index)) {
            let gsi;
            (gsis, gsi) = gsis.allocate(FIRST_MSI_GSI..=LAST_MSI_GSI, vector)?;
            let interrupt = EventFd::new(EFD_NONBLOCK)?;
            signals.push(interrupt.try_clone()?);
            interrupts.push((gsi, interrupt));
        }

        self.bus = bus;
        self.gsis = gsis;
        self.interrupts.extend(interrupts);
        Ok((path, signals))
    }

    pub(crate) fn save(&self) -> PciState {
        let vectors = self.gsis.records().map(|(_, &vector)| vector);
        PciState {
            bus: self.bus.save(),
            pending: vectors.filter(|&vector| self.is_pending(vector)).collect(),
        }
    }

    /// Goes on from `saved`, which must have the same functions. The interrupt controllers of `vm`
    /// must have their state already.
    pub(crate) fn restore(&mut self, vm: &KvmVm, saved: &PciState) -> Result<(), BusMismatchError> {
        self.bus = self.bus.clone().with_saved(&saved.bus)?;
        for (gsi, vector) in self.gsis.records() {
            if saved.pending.contains(vector) {
                let _ = self.interrupts[&gsi].write(1);
            }
        }
        self.update_routes(vm);
        self.update_doorbells(vm);
        Ok(())
    }

    /// Returns when `vm` has passed on all interrupts that devices have raised and the guest
    /// accepts. KVM leaves some to a kernel thread, but waits for it when an eventfd is unbound.
    pub(crate) fn flush_interrupts(&mut self, vm: &KvmVm) {
        for gsi in self.routes.bound.clone() {
            self.unbind(vm, gsi);
        }
        self.update_routes(vm);
    }

    fn unbind(&mut self, vm: &KvmVm, gsi: Gsi) {
        match vm.unregister_irqfd(&self.interrupts[&gsi], gsi) {
            Ok(()) => {
                self.routes.bound.remove(&gsi);
            }
            Err(error) => warn!("Failed to mask {gsi:?}: {error}"),
        }
    }

    /// Has writes to `target` signal `doorbell`, from the next time the guest writes to the
    /// configuration space. The device has to do the same with writes that reach it.
    pub(crate) fn add_doorbell(&mut self, target: BarTarget, doorbell: EventFd) {
        self.doorbells.insert(target, doorbell);
    }

    /// Returns the configuration register at `addr`, or `None` if `addr` is not in the ECAM window.
    pub(crate) fn decode_config(&self, addr: Gpa) -> Option<(Bdf, u16)> {
        self.ecam.decode(addr)
    }

    pub(crate) fn read_config(&self, bdf: Bdf, offset: u16, data: &mut [u8]) {
        self.bus.read_config(bdf, offset, data);
    }

    /// Writes configuration registers. `vm` follows the change by the time this returns.
    ///
    /// Returns the function that this reset, if any, whose device the caller has to reset too.
    #[must_use]
    pub(crate) fn write_config(
        &mut self,
        vm: &KvmVm,
        bdf: Bdf,
        offset: u16,
        data: &[u8],
    ) -> Option<FunctionPath> {
        let reset = self.bus.write_config(bdf, offset, data);
        self.update_routes(vm);
        self.update_doorbells(vm);
        reset
    }

    /// Returns what the bridge passes an access to `addr` on to, if anything.
    pub(crate) fn decode_memory(&self, addr: Gpa) -> Option<BarTarget> {
        let (path, bar, offset) = self.bus.decode_memory(&self.mmio32, addr)?;
        Some(BarTarget { path, bar, offset })
    }

    /// Reads the MSI-X structures, if `target` is part of them. Returns whether it is.
    pub(crate) fn read_msix(&self, target: BarTarget, data: &mut [u8]) -> bool {
        let BarTarget { path, bar, offset } = target;
        self.bus.function(path).is_some_and(|function| {
            function.read_msix(bar, offset, data, |vector| self.is_pending((path, vector)))
        })
    }

    /// Writes the MSI-X structures, if `target` is part of them. Returns whether it is. `vm`
    /// follows the change by the time this returns.
    pub(crate) fn write_msix(&mut self, vm: &KvmVm, target: BarTarget, data: &[u8]) -> bool {
        let BarTarget { path, bar, offset } = target;
        let written = self
            .bus
            .function_mut(path)
            .is_some_and(|function| function.write_msix(bar, offset, data));
        if written {
            self.update_routes(vm);
        }
        written
    }

    /// Whether a device raised `vector` and KVM has not been able to deliver it.
    fn is_pending(&self, vector: Vector) -> bool {
        // KVM drains bound eventfds as soon as they are signaled.
        self.gsis
            .records()
            .find(|&(_, &owner)| owner == vector)
            .is_some_and(|(gsi, _)| {
                !self.routes.bound.contains(&gsi) && is_signaled(&self.interrupts[&gsi])
            })
    }

    /// Returns the MSIs that KVM should send right now.
    fn wanted_msis(&self) -> BTreeMap<Gsi, MsiMessage> {
        let deliverable: BTreeMap<Vector, MsiMessage> = self.bus.deliverable_msis().collect();
        self.gsis
            .records()
            .filter_map(|(gsi, vector)| Some((gsi, *deliverable.get(vector)?)))
            .collect()
    }

    /// Has KVM send the MSIs it should.
    ///
    /// `routes` records only what KVM accepted. A step that fails costs the device interrupts, but
    /// the guest runs on, and the next write by the guest tries the step again.
    fn update_routes(&mut self, vm: &KvmVm) {
        let plan = self.routes.plan(&self.wanted_msis());
        for gsi in plan.unbind {
            self.unbind(vm, gsi);
        }
        if let Some(messages) = plan.set_messages {
            if let Err(error) = vm.set_msi_routes(&messages) {
                warn!("Failed to route MSIs: {error}");
                return;
            }
            self.routes.messages = messages;
        }
        for gsi in plan.bind {
            match vm.register_irqfd(&self.interrupts[&gsi], gsi) {
                Ok(()) => {
                    self.routes.bound.insert(gsi);
                }
                Err(error) => warn!("Failed to unmask {gsi:?}: {error}"),
            }
        }
    }

    /// Has KVM answer the doorbells where the guest finds them now. Those it does not take stay on
    /// the slow path.
    fn update_doorbells(&mut self, vm: &KvmVm) {
        let wanted = self
            .doorbells
            .keys()
            .filter_map(|&target| {
                let BarTarget { path, bar, offset } = target;
                let addr = self.bus.locate(&self.mmio32, path, bar, offset)?;
                Some((addr, target))
            })
            .collect();
        let plan = doorbells::plan(&self.kvm_doorbells, &wanted);
        for (addr, target) in plan.remove {
            match vm.unregister_ioeventfd(&self.doorbells[&target], addr) {
                Ok(()) => {
                    self.kvm_doorbells.remove(&addr);
                }
                Err(error) => warn!("Failed to remove the doorbell at {addr:?}: {error}"),
            }
        }
        for (addr, target) in plan.add {
            match vm.register_ioeventfd(&self.doorbells[&target], addr) {
                Ok(()) => {
                    self.kvm_doorbells.insert(addr, target);
                }
                Err(error) => warn!("Failed to add the doorbell at {addr:?}: {error}"),
            }
        }
    }
}

/// Returns whether the counter of `eventfd` is not zero, without changing it.
fn is_signaled(eventfd: &EventFd) -> bool {
    // SAFETY: `eventfd` keeps the descriptor open for as long as it is borrowed.
    let fd = unsafe { BorrowedFd::borrow_raw(eventfd.as_raw_fd()) };
    let mut fds = [PollFd::from_borrowed_fd(fd, PollFlags::IN)];
    event::poll(&mut fds, Some(&Timespec::default())).is_ok_and(|ready| ready > 0)
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU16;
    use std::thread;
    use std::time::{Duration, Instant};

    use pci::{Bar, BarIndex, BarWidth, ClassCode, DeviceId, Ecam, Function, MsixLayout};
    use primitive::{Bdf, FunctionPath, GpaRange, Pow2, VcpuId};
    use vmm_sys_util::eventfd::{EFD_NONBLOCK, EventFd};

    use super::{BarTarget, PciHost, Placement};
    use crate::kvm::{KvmContext, KvmVcpu, KvmVm, VcpuExit, setup_real_mode_vcpu};

    const BAR: u64 = 0xc010_0000;
    const PENDING: u64 = 0x800;
    /// Enables the local APIC, which ignores interrupts otherwise.
    const APIC_SPURIOUS: usize = 0xf0;
    /// Interrupts the local APIC has accepted, 32 vectors in every 16 bytes.
    const APIC_REQUESTS: usize = 0x200;

    /// Creates a function with two vectors, whose BAR also has room for registers.
    fn function() -> Function {
        let id = DeviceId {
            vendor: 0x1234,
            device: 0x5678,
            revision: 0,
        };
        let class = ClassCode {
            base: 0xff,
            sub: 0,
            interface: 0,
        };
        let index = BarIndex::new(0).unwrap();
        let bar = Bar::new(index, BarWidth::Bits32, Pow2::new(0x1000).unwrap()).unwrap();
        let vectors = NonZeroU16::new(2).unwrap();
        let layout = MsixLayout::new(vectors, index, 0, PENDING as u32).unwrap();
        Function::new(id, class).with_bar(bar).with_msix(layout)
    }

    /// Returns where the guest finds a function on the root bus.
    fn bdf(path: FunctionPath) -> Bdf {
        Bdf {
            bus: 0,
            devfn: path.devfn(),
        }
    }

    fn empty_host() -> PciHost {
        let ecam = Ecam::new(0xe000_0000.into(), 0).unwrap();
        let mmio32 = GpaRange::new(0xc000_0000.into(), 0xdfff_ffff.into()).unwrap();
        PciHost::new(ecam, mmio32)
    }

    /// A VM with a function that has two vectors. Its vCPU never runs, so interrupts stay in the
    /// local APIC, where the test finds them.
    struct Fixture {
        vm: KvmVm,
        vcpu: KvmVcpu,
        host: PciHost,
        bdf: Bdf,
        signals: Vec<EventFd>,
    }

    impl Fixture {
        fn new() -> Self {
            let ctx = KvmContext::from_dev_path("/dev/kvm").unwrap();
            let vm = KvmVm::create(&ctx).unwrap().create_irqchip().unwrap();
            let vcpu = vm.create_vcpu(VcpuId::new(0)).unwrap();
            let mut lapic = vcpu.lapic().unwrap();
            lapic.regs[APIC_SPURIOUS + 1] |= 1;
            vcpu.set_lapic(&lapic).unwrap();

            let mut host = empty_host();
            let (path, signals) = host.add_function(function(), Placement::RootBus).unwrap();
            let mut fixture = Self {
                vm,
                vcpu,
                host,
                bdf: bdf(path),
                signals,
            };
            fixture.write_config(0x10, &(BAR as u32).to_le_bytes());
            fixture.write_config(0x04, &[0b110]);
            fixture.write_config(0x43, &[0x80]);
            fixture
        }

        fn write_config(&mut self, offset: u16, data: &[u8]) {
            let reset = self.host.write_config(&self.vm, self.bdf, offset, data);
            assert_eq!(reset, None);
        }

        fn write_memory(&mut self, offset: u64, data: u32) {
            let addr = (BAR + offset).into();
            let target = self.host.decode_memory(addr).unwrap();
            assert!(self.host.write_msix(&self.vm, target, &data.to_le_bytes()));
        }

        /// Has `vector` interrupt the vCPU with `cpu_vector`, but leaves the mask alone.
        fn set_message(&mut self, vector: u64, cpu_vector: u8) {
            self.write_memory(vector * 16, 0xfee0_0000);
            self.write_memory(vector * 16 + 8, cpu_vector.into());
        }

        fn set_masked(&mut self, vector: u64, masked: bool) {
            self.write_memory(vector * 16 + 12, masked.into());
        }

        fn pending(&self) -> u8 {
            let mut data = [0; 8];
            let target = self.host.decode_memory((BAR + PENDING).into()).unwrap();
            assert!(self.host.read_msix(target, &mut data));
            data[0]
        }

        /// Takes the interrupt `cpu_vector` out of the local APIC, if it is there.
        fn take(&self, cpu_vector: u8) -> bool {
            let byte = APIC_REQUESTS
                + usize::from(cpu_vector / 32) * 16
                + usize::from(cpu_vector % 32 / 8);
            let bit = 1 << (cpu_vector % 8);
            let mut lapic = self.vcpu.lapic().unwrap();
            let there = lapic.regs[byte] as u8 & bit != 0;
            lapic.regs[byte] = (lapic.regs[byte] as u8 & !bit) as _;
            self.vcpu.set_lapic(&lapic).unwrap();
            there
        }

        /// Like [`Self::take`], but gives KVM time to inject from its work queue.
        fn wait_and_take(&self, cpu_vector: u8) -> bool {
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline {
                if self.take(cpu_vector) {
                    return true;
                }
                thread::sleep(Duration::from_millis(1));
            }
            false
        }
    }

    /// Long enough for KVM to inject an interrupt from its work queue that must not come.
    const QUIET: Duration = Duration::from_millis(50);

    #[test]
    fn an_unmasked_vector_reaches_the_vcpu() {
        let mut fixture = Fixture::new();
        fixture.set_message(0, 0x41);
        fixture.set_message(1, 0x52);
        fixture.set_masked(0, false);
        fixture.set_masked(1, false);

        fixture.signals[1].write(1).unwrap();
        assert!(fixture.wait_and_take(0x52));
        assert!(!fixture.take(0x41));
        assert_eq!(fixture.pending(), 0);

        // An unmasked vector may also be redirected.
        fixture.set_message(1, 0x63);
        fixture.signals[1].write(1).unwrap();
        assert!(fixture.wait_and_take(0x63));
        assert!(!fixture.take(0x52));
    }

    #[test]
    fn a_masked_vector_is_pending_until_it_is_delivered_once() {
        let mut fixture = Fixture::new();
        fixture.set_message(0, 0x41);
        for _ in 0..3 {
            fixture.signals[0].write(1).unwrap();
        }
        thread::sleep(QUIET);
        assert!(!fixture.take(0x41));
        assert_eq!(fixture.pending(), 0b01);

        fixture.set_masked(0, false);
        assert!(fixture.wait_and_take(0x41));
        assert_eq!(fixture.pending(), 0);

        // It was delivered, so masking and unmasking must not bring it back.
        fixture.set_masked(0, true);
        assert_eq!(fixture.pending(), 0);
        fixture.set_masked(0, false);
        thread::sleep(QUIET);
        assert!(!fixture.take(0x41));
    }

    #[test]
    fn the_function_mask_and_bus_mastering_hold_interrupts_back() {
        let mut fixture = Fixture::new();
        fixture.set_message(0, 0x41);
        fixture.set_masked(0, false);

        for (hold, release) in [((0x43, 0xc0), (0x43, 0x80)), ((0x04, 0b010), (0x04, 0b110))] {
            fixture.write_config(hold.0, &[hold.1]);
            fixture.signals[0].write(1).unwrap();
            thread::sleep(QUIET);
            assert!(!fixture.take(0x41));
            assert_eq!(fixture.pending(), 0b01);

            fixture.write_config(release.0, &[release.1]);
            assert!(fixture.wait_and_take(0x41));
        }
    }

    #[test]
    fn a_new_vm_delivers_what_the_old_one_left_pending() {
        let mut old = Fixture::new();
        old.set_message(0, 0x41);
        old.set_message(1, 0x52);
        old.set_masked(1, false);
        for signal in &old.signals {
            signal.write(1).unwrap();
        }
        old.host.flush_interrupts(&old.vm);
        // No need to wait.
        assert!(old.take(0x52));
        let saved = old.host.save();
        assert_eq!(saved.pending.len(), 1);

        let mut new = Fixture::new();
        new.host.restore(&new.vm, &saved).unwrap();
        assert_eq!(new.host.save(), saved);
        assert_eq!(new.pending(), 0b01);
        new.signals[1].write(1).unwrap();
        assert!(new.wait_and_take(0x52));
        assert!(!new.take(0x41));
        new.set_masked(0, false);
        assert!(new.wait_and_take(0x41));
    }

    /// Where the doorbell is in the BAR.
    const DOORBELL: u64 = 0x100;
    /// Some other register.
    const REGISTER: u64 = 0x200;

    /// Has the guest go on until it makes `vmm-main` handle a write, and returns to which offset
    /// from [`BAR`].
    fn next_exit(vcpu: &mut KvmVcpu) -> u64 {
        match vcpu.run().unwrap() {
            VcpuExit::MmioWrite { addr, .. } => addr.raw() - BAR,
            exit => panic!("unexpected exit: {exit:?}"),
        }
    }

    #[test]
    fn kvm_answers_a_doorbell_only_where_the_guest_has_put_it() {
        // Writes to both in turn, forever.
        let code = [
            0xa3, 0x00, 0x01, // mov [0x100], ax
            0xa3, 0x00, 0x02, // mov [0x200], ax
            0xeb, 0xf8, // jmp to the start
        ];
        let (vm, _page, mut vcpu) = setup_real_mode_vcpu(&code);
        let mut sregs = vcpu.sregs().unwrap();
        sregs.ds.base = BAR;
        vcpu.set_sregs(&sregs).unwrap();

        let mut host = empty_host();
        let mut add = || {
            let (path, _signals) = host.add_function(function(), Placement::RootBus).unwrap();
            let target = BarTarget {
                path,
                bar: BarIndex::new(0).unwrap(),
                offset: DOORBELL,
            };
            let doorbell = EventFd::new(EFD_NONBLOCK).unwrap();
            host.add_doorbell(target, doorbell.try_clone().unwrap());
            (bdf(path), doorbell)
        };
        let (first, first_doorbell) = add();
        let (second, second_doorbell) = add();
        assert_eq!(next_exit(&mut vcpu), DOORBELL);
        assert_eq!(next_exit(&mut vcpu), REGISTER);

        // Both are at the same address, where the first one answers.
        for bdf in [second, first] {
            let _ = host.write_config(&vm, bdf, 0x10, &(BAR as u32).to_le_bytes());
            let _ = host.write_config(&vm, bdf, 0x04, &[0b010]);
        }
        assert_eq!(next_exit(&mut vcpu), REGISTER);
        assert_eq!(first_doorbell.read().unwrap(), 1);
        assert!(second_doorbell.read().is_err());

        // Without the first one there, it is up to the second.
        let _ = host.write_config(&vm, first, 0x10, &(BAR as u32 + 0x1000).to_le_bytes());
        assert_eq!(next_exit(&mut vcpu), REGISTER);
        assert_eq!(second_doorbell.read().unwrap(), 1);
        assert!(first_doorbell.read().is_err());

        let _ = host.write_config(&vm, second, 0x04, &[0]);
        assert_eq!(next_exit(&mut vcpu), DOORBELL);
        assert!(second_doorbell.read().is_err());
    }
}

//! Guest physical address records and their host-local realization.
//!
//! Planning and replay are pure. Restore validates recorded addresses instead
//! of allocating them again. Device views retain removed mappings through Arc.
#![allow(dead_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::num::NonZeroU64;
use std::os::fd::{AsRawFd, BorrowedFd, OwnedFd};
use std::sync::Arc;

use anyhow::{Context, ensure};
use kvm_bindings::kvm_userspace_memory_region;
use kvm_ioctls::{Cap, VmFd};
use serde::{Deserialize, Serialize};
use vm_memory::{
    GuestAddress, GuestAddressSpace, GuestMemoryAtomic, GuestMemoryLoadGuard, GuestMemoryMmap,
    GuestMemoryRegion, GuestRegionMmap,
};

pub type Gpa = GuestAddress;
const MIB: u64 = 1 << 20;
const GIB: u64 = 1 << 30;
const PAGE_SIZE: u64 = 4096;

// GuestAddress has no serde representation. Addresses on disk are explicitly u64.
mod gpa_serde {
    use serde::{Deserialize, Deserializer, Serializer};
    use vm_memory::GuestAddress;

    pub fn serialize<S: Serializer>(
        address: &GuestAddress,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.serialize_u64(address.0)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<GuestAddress, D::Error> {
        u64::deserialize(deserializer).map(GuestAddress)
    }
}

/// A non-empty GPA range `[start, start + len)` whose end does not overflow.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "RangeRecord")]
pub struct GpaRange {
    #[serde(with = "gpa_serde")]
    start: Gpa,
    len: NonZeroU64,
}

#[derive(Deserialize)]
struct RangeRecord {
    start: u64,
    len: NonZeroU64,
}

impl TryFrom<RangeRecord> for GpaRange {
    type Error = &'static str;

    fn try_from(record: RangeRecord) -> Result<Self, Self::Error> {
        Self::new(GuestAddress(record.start), record.len.get()).ok_or("GPA range end overflows")
    }
}

impl GpaRange {
    /// `None` if `len == 0` or `start + len` overflows.
    pub fn new(start: Gpa, len: u64) -> Option<Self> {
        let len = NonZeroU64::new(len)?;
        start.0.checked_add(len.get())?;
        Some(Self { start, len })
    }

    pub fn start(&self) -> Gpa {
        self.start
    }

    pub fn len(&self) -> NonZeroU64 {
        self.len
    }

    /// Exclusive, guaranteed representable by construction and deserialization.
    pub fn end(&self) -> Gpa {
        GuestAddress(self.start.0 + self.len.get())
    }

    pub fn contains(&self, other: &GpaRange) -> bool {
        self.start <= other.start && other.end() <= self.end()
    }

    pub fn overlaps(&self, other: &GpaRange) -> bool {
        self.start < other.end() && other.start < self.end()
    }
}

/// Guest RAM size: non-zero, a multiple of 1 MiB.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "NonZeroU64", into = "NonZeroU64")]
pub struct RamSize(NonZeroU64);

impl TryFrom<NonZeroU64> for RamSize {
    type Error = &'static str;

    fn try_from(bytes: NonZeroU64) -> Result<Self, Self::Error> {
        if bytes.get().is_multiple_of(MIB) {
            Ok(Self(bytes))
        } else {
            Err("RAM size must be a multiple of 1 MiB")
        }
    }
}

impl From<RamSize> for NonZeroU64 {
    fn from(size: RamSize) -> Self {
        size.0
    }
}

impl RamSize {
    pub fn from_mib(mib: u32) -> Option<Self> {
        NonZeroU64::new(u64::from(mib) * MIB).map(Self)
    }

    pub fn bytes(&self) -> NonZeroU64 {
        self.0
    }
}

/// Guest physical address width, in `32..=52`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "u8", into = "u8")]
pub struct PhysBits(u8);

impl TryFrom<u8> for PhysBits {
    type Error = &'static str;

    fn try_from(bits: u8) -> Result<Self, Self::Error> {
        Self::new(bits).ok_or("physical address width must be in 32..=52")
    }
}

impl From<PhysBits> for u8 {
    fn from(bits: PhysBits) -> Self {
        bits.0
    }
}

impl PhysBits {
    pub fn new(bits: u8) -> Option<Self> {
        (32..=52).contains(&bits).then_some(Self(bits))
    }

    pub fn bits(&self) -> u8 {
        self.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WindowKind {
    BootRam,
    /// Address space reserved for runtime RAM; empty at boot.
    HotplugRam,
    PciMmio32,
    PciEcam,
    PciMmio64,
    Platform(PlatformMmio),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum PlatformMmio {
    IoApic,
    LocalApic,
    /// Three pages for KVM_SET_TSS_ADDR.
    KvmTss,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Window {
    pub kind: WindowKind,
    pub range: GpaRange,
}

/// Windows are sorted, disjoint, page-aligned and below `1 << phys_bits`.
/// Architectural platform windows and ECAM must be present at their fixed addresses.
/// RAM and PCI windows may be fragmented; replay never merges or replans them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "MapRecord")]
pub struct AddressMap {
    phys_bits: PhysBits,
    windows: Vec<Window>,
}

#[derive(Deserialize)]
struct MapRecord {
    phys_bits: PhysBits,
    windows: Vec<Window>,
}

impl TryFrom<MapRecord> for AddressMap {
    type Error = PlanError;

    fn try_from(record: MapRecord) -> Result<Self, Self::Error> {
        Self::replay(record.phys_bits, record.windows)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MapRequest {
    pub boot_ram: RamSize,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PlanError {
    #[error("address space exhausted: need end {needed:#x}, available {available:#x}")]
    AddressSpaceExhausted { needed: u64, available: u64 },
    #[error("invalid address map: {0}")]
    InvalidMap(&'static str),
}

pub mod x86_64 {
    pub const MMIO32_START: u64 = 0xC000_0000;
    pub const ECAM_START: u64 = 0xE000_0000;
    pub const ECAM_SIZE: u64 = 256 << 20;
    pub const IOAPIC_START: u64 = 0xFEC0_0000;
    pub const LAPIC_START: u64 = 0xFEE0_0000;
    pub const KVM_TSS_START: u64 = 0xFFFB_D000;
    pub const RAM_64BIT_START: u64 = 1 << 32;
    pub const LEGACY_HOLE_START: u64 = 0x9_FC00;
    pub const HIMEM_START: u64 = 0x10_0000;
}

fn align_up(value: u64, align: u64) -> Option<u64> {
    value.checked_add(align - 1).map(|v| v & !(align - 1))
}

fn platform_range(kind: PlatformMmio) -> GpaRange {
    use x86_64::*;
    let (start, size) = match kind {
        PlatformMmio::IoApic => (IOAPIC_START, PAGE_SIZE),
        PlatformMmio::LocalApic => (LAPIC_START, PAGE_SIZE),
        PlatformMmio::KvmTss => (KVM_TSS_START, 3 * PAGE_SIZE),
    };
    GpaRange::new(GuestAddress(start), size).expect("architectural range is valid")
}

impl AddressMap {
    /// Boot RAM fills below 3 GiB first and continues at 4 GiB. The 64-bit
    /// PCI window takes the remaining space, starting on a 1 GiB boundary.
    pub fn plan(request: &MapRequest, phys_bits: PhysBits) -> Result<Self, PlanError> {
        use x86_64::*;
        let bytes = request.boot_ram.bytes().get();
        let low = bytes.min(MMIO32_START);
        let high = bytes - low;
        let high_end =
            RAM_64BIT_START
                .checked_add(high)
                .ok_or(PlanError::AddressSpaceExhausted {
                    needed: u64::MAX,
                    available: 1 << phys_bits.bits(),
                })?;
        let limit = 1 << phys_bits.bits();
        if high_end > limit {
            return Err(PlanError::AddressSpaceExhausted {
                needed: high_end,
                available: limit,
            });
        }
        let mut windows = vec![
            Window {
                kind: WindowKind::BootRam,
                range: GpaRange::new(GuestAddress(0), low).unwrap(),
            },
            Window {
                kind: WindowKind::PciMmio32,
                range: GpaRange::new(GuestAddress(MMIO32_START), ECAM_START - MMIO32_START)
                    .unwrap(),
            },
            Window {
                kind: WindowKind::PciEcam,
                range: GpaRange::new(GuestAddress(ECAM_START), ECAM_SIZE).unwrap(),
            },
        ];
        for kind in [
            PlatformMmio::IoApic,
            PlatformMmio::LocalApic,
            PlatformMmio::KvmTss,
        ] {
            windows.push(Window {
                kind: WindowKind::Platform(kind),
                range: platform_range(kind),
            });
        }
        if high != 0 {
            windows.push(Window {
                kind: WindowKind::BootRam,
                range: GpaRange::new(GuestAddress(RAM_64BIT_START), high).unwrap(),
            });
        }
        let pci_start = align_up(high_end, GIB).expect("physical address limit is at most 52 bits");
        if pci_start < limit {
            windows.push(Window {
                kind: WindowKind::PciMmio64,
                range: GpaRange::new(GuestAddress(pci_start), limit - pci_start).unwrap(),
            });
        }
        Self::replay(phys_bits, windows)
    }

    /// Validates records without sorting, filling gaps, or changing addresses.
    /// The restoring caller supplies its supported physical address width.
    pub fn replay(phys_bits: PhysBits, windows: Vec<Window>) -> Result<Self, PlanError> {
        use x86_64::*;
        let limit = 1 << phys_bits.bits();
        u32::try_from(windows.len())
            .map_err(|_| PlanError::InvalidMap("too many windows for RAM region ids"))?;
        let mut previous_end = 0;
        let mut platforms = BTreeSet::new();
        let mut ecam = false;
        for window in &windows {
            let start = window.range.start().0;
            let end = window.range.end().0;
            if end > limit {
                return Err(PlanError::AddressSpaceExhausted {
                    needed: end,
                    available: limit,
                });
            }
            if start < previous_end {
                return Err(PlanError::InvalidMap("windows are unsorted or overlap"));
            }
            if !start.is_multiple_of(PAGE_SIZE) || !end.is_multiple_of(PAGE_SIZE) {
                return Err(PlanError::InvalidMap("window is not page-aligned"));
            }
            previous_end = end;
            let admitted = match window.kind {
                WindowKind::BootRam => end <= MMIO32_START || start >= RAM_64BIT_START,
                WindowKind::HotplugRam => start >= RAM_64BIT_START,
                WindowKind::PciMmio32 => start >= MMIO32_START && end <= ECAM_START,
                WindowKind::PciEcam => {
                    let valid = !ecam && start == ECAM_START && end == ECAM_START + ECAM_SIZE;
                    ecam = true;
                    valid
                }
                WindowKind::PciMmio64 => start >= RAM_64BIT_START,
                WindowKind::Platform(kind) => {
                    platforms.insert(kind) && window.range == platform_range(kind)
                }
            };
            if !admitted {
                return Err(PlanError::InvalidMap(
                    "window kind or architectural address is invalid",
                ));
            }
        }
        if !ecam || platforms.len() != 3 {
            return Err(PlanError::InvalidMap(
                "missing architectural platform window or ECAM",
            ));
        }
        Ok(Self { phys_bits, windows })
    }

    pub fn phys_bits(&self) -> PhysBits {
        self.phys_bits
    }

    pub fn windows(&self) -> &[Window] {
        &self.windows
    }

    pub fn window_of(&self, range: &GpaRange) -> Option<&Window> {
        self.windows
            .iter()
            .find(|window| window.range.contains(range))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Owner {
    LegacyHole,
    BootInfo,
    Cmdline,
    AcpiTables,
    Kernel,
    Initrd,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Placement {
    Fixed(#[serde(with = "gpa_serde")] Gpa),
    /// Alignment must be a power of two. Top-down chooses the highest fit.
    Anywhere {
        align: u64,
        top_down: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GrantRequest {
    pub owner: Owner,
    pub size: NonZeroU64,
    pub placement: Placement,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Grant {
    pub owner: Owner,
    pub range: GpaRange,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum GrantError {
    #[error("no space or invalid placement for {0:?}")]
    NoSpace(GrantRequest),
    #[error("grant {grant:?} overlaps {existing:?}")]
    Overlaps { grant: Grant, existing: Grant },
    #[error("grant is outside an admissible window: {0:?}")]
    OutsideWindow(Grant),
}

fn legacy_range() -> GpaRange {
    GpaRange::new(
        GuestAddress(x86_64::LEGACY_HOLE_START),
        x86_64::HIMEM_START - x86_64::LEGACY_HOLE_START,
    )
    .unwrap()
}

fn admits_grant(map: &AddressMap, grant: &Grant) -> bool {
    map.window_of(&grant.range)
        .is_some_and(|w| w.kind == WindowKind::BootRam)
        && (grant.owner != Owner::LegacyHole || grant.range == legacy_range())
}

/// All allocations, serialized as an address-ordered list, not GuestAddress keys.
/// Law: replay of any successfully granted ledger gives that same ledger.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "Vec<Grant>", into = "Vec<Grant>")]
pub struct GpaLedger {
    grants: BTreeMap<Gpa, Grant>,
}

impl From<GpaLedger> for Vec<Grant> {
    fn from(ledger: GpaLedger) -> Self {
        ledger.grants.into_values().collect()
    }
}

impl TryFrom<Vec<Grant>> for GpaLedger {
    type Error = GrantError;

    fn try_from(grants: Vec<Grant>) -> Result<Self, Self::Error> {
        let mut ledger = Self::default();
        for grant in grants {
            ledger.insert(grant)?;
        }
        Ok(ledger)
    }
}

impl GpaLedger {
    fn insert(&mut self, grant: Grant) -> Result<(), GrantError> {
        for existing in self.grants.values() {
            if grant.range.overlaps(&existing.range) {
                return Err(GrantError::Overlaps {
                    grant,
                    existing: existing.clone(),
                });
            }
        }
        self.grants.insert(grant.range.start(), grant);
        Ok(())
    }

    /// Policy runs only on first allocation. First-fit and highest-fit search
    /// every admissible window and every hole between existing grants.
    pub fn grant(
        &self,
        map: &AddressMap,
        request: &GrantRequest,
    ) -> Result<(Self, Grant), GrantError> {
        let range = match request.placement {
            Placement::Fixed(start) => GpaRange::new(start, request.size.get()),
            Placement::Anywhere { align, top_down } => {
                if !align.is_power_of_two() {
                    return Err(GrantError::NoSpace(request.clone()));
                }
                let mut chosen = None;
                for window in map
                    .windows()
                    .iter()
                    .filter(|w| w.kind == WindowKind::BootRam)
                {
                    let range = if request.owner == Owner::LegacyHole {
                        let legacy = legacy_range();
                        if !window.range.contains(&legacy) || request.size != legacy.len() {
                            continue;
                        }
                        legacy
                    } else {
                        window.range
                    };
                    let mut cursor = range.start().0;
                    // Grants are ordered by address, so holes are considered in address order.
                    for existing in self.grants.values() {
                        if !range.overlaps(&existing.range) {
                            continue;
                        }
                        self.fit_hole(
                            cursor,
                            existing.range.start().0.max(cursor),
                            request,
                            align,
                            top_down,
                            &mut chosen,
                        );
                        cursor = existing.range.end().0.max(cursor).min(range.end().0);
                    }
                    self.fit_hole(cursor, range.end().0, request, align, top_down, &mut chosen);
                    if chosen.is_some() && !top_down {
                        break;
                    }
                }
                chosen
            }
        }
        .ok_or_else(|| GrantError::NoSpace(request.clone()))?;
        let grant = Grant {
            owner: request.owner.clone(),
            range,
        };
        if !admits_grant(map, &grant) {
            return Err(GrantError::OutsideWindow(grant));
        }
        let mut next = self.clone();
        next.insert(grant.clone())?;
        Ok((next, grant))
    }

    fn fit_hole(
        &self,
        start: u64,
        end: u64,
        request: &GrantRequest,
        align: u64,
        top_down: bool,
        chosen: &mut Option<GpaRange>,
    ) {
        if chosen.is_some() && !top_down {
            return;
        }
        let address = if top_down {
            end.checked_sub(request.size.get())
                .map(|v| v & !(align - 1))
        } else {
            align_up(start, align)
        };
        if let Some(address) = address
            && let Some(range) = GpaRange::new(GuestAddress(address), request.size.get())
            && address >= start
            && range.end().0 <= end
        {
            *chosen = Some(range);
        }
    }

    /// Replay checks admissibility and overlap, without running placement policy.
    pub fn replay(
        map: &AddressMap,
        grants: impl IntoIterator<Item = Grant>,
    ) -> Result<Self, GrantError> {
        let mut ledger = Self::default();
        for grant in grants {
            if !admits_grant(map, &grant) {
                return Err(GrantError::OutsideWindow(grant));
            }
            ledger.insert(grant)?;
        }
        Ok(ledger)
    }

    pub fn grants(&self) -> impl Iterator<Item = &Grant> {
        self.grants.values()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct RegionId(pub u32);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RegionRole {
    BootLow,
    BootHigh,
    Hotplug,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RamRegion {
    pub id: RegionId,
    pub role: RegionRole,
    pub range: GpaRange,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LayoutChange {
    Add(RamRegion),
    Remove(RegionId),
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LayoutError {
    #[error("duplicate RAM region id {0:?}")]
    DuplicateId(RegionId),
    #[error("unknown RAM region id {0:?}")]
    UnknownId(RegionId),
    #[error("RAM region {region:?} overlaps {existing:?}")]
    Overlaps {
        region: RamRegion,
        existing: RegionId,
    },
    #[error("RAM region is outside an admissible window: {0:?}")]
    OutsideWindow(RamRegion),
    #[error("RAM region is not page-aligned: {0:?}")]
    Unaligned(RamRegion),
}

/// RAM is a mutable set of recorded regions, not two hard-coded mappings.
/// Laws: replay folds apply; applying diff(a, b) to a gives b.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "Vec<RamRegion>", into = "Vec<RamRegion>")]
pub struct MemoryLayout {
    regions: BTreeMap<RegionId, RamRegion>,
}

impl From<MemoryLayout> for Vec<RamRegion> {
    fn from(layout: MemoryLayout) -> Self {
        layout.regions.into_values().collect()
    }
}

impl TryFrom<Vec<RamRegion>> for MemoryLayout {
    type Error = LayoutError;

    fn try_from(regions: Vec<RamRegion>) -> Result<Self, Self::Error> {
        let mut layout = Self::default();
        for region in regions {
            layout.insert(region)?;
        }
        Ok(layout)
    }
}

impl MemoryLayout {
    /// One region per BootRam window, ids assigned in window order.
    pub fn boot(map: &AddressMap) -> Self {
        let mut regions = BTreeMap::new();
        for (id, window) in map
            .windows()
            .iter()
            .filter(|w| w.kind == WindowKind::BootRam)
            .enumerate()
        {
            let id = RegionId(u32::try_from(id).expect("replay validates the window count"));
            let role = if window.range.start().0 < x86_64::RAM_64BIT_START {
                RegionRole::BootLow
            } else {
                RegionRole::BootHigh
            };
            regions.insert(
                id,
                RamRegion {
                    id,
                    role,
                    range: window.range,
                },
            );
        }
        Self { regions }
    }

    fn insert(&mut self, region: RamRegion) -> Result<(), LayoutError> {
        if self.regions.contains_key(&region.id) {
            return Err(LayoutError::DuplicateId(region.id));
        }
        if !region.range.start().0.is_multiple_of(PAGE_SIZE)
            || !region.range.len().get().is_multiple_of(PAGE_SIZE)
        {
            return Err(LayoutError::Unaligned(region));
        }
        for existing in self.regions.values() {
            if region.range.overlaps(&existing.range) {
                return Err(LayoutError::Overlaps {
                    region,
                    existing: existing.id,
                });
            }
        }
        self.regions.insert(region.id, region);
        Ok(())
    }

    pub fn apply(&self, map: &AddressMap, change: &LayoutChange) -> Result<Self, LayoutError> {
        let mut next = self.clone();
        match *change {
            LayoutChange::Add(region) => {
                let admitted =
                    map.window_of(&region.range)
                        .is_some_and(|w| match (region.role, w.kind) {
                            (RegionRole::BootLow, WindowKind::BootRam) => {
                                region.range.end().0 <= x86_64::MMIO32_START
                            }
                            (RegionRole::BootHigh, WindowKind::BootRam) => {
                                region.range.start().0 >= x86_64::RAM_64BIT_START
                            }
                            (RegionRole::Hotplug, WindowKind::HotplugRam) => true,
                            _ => false,
                        });
                if !admitted {
                    return Err(LayoutError::OutsideWindow(region));
                }
                next.insert(region)?;
            }
            LayoutChange::Remove(id) => {
                if next.regions.remove(&id).is_none() {
                    return Err(LayoutError::UnknownId(id));
                }
            }
        }
        Ok(next)
    }

    pub fn replay(map: &AddressMap, changes: &[LayoutChange]) -> Result<Self, LayoutError> {
        let mut layout = Self::default();
        for change in changes {
            layout = layout.apply(map, change)?;
        }
        Ok(layout)
    }

    /// Removals before additions, both in id order. A changed id is removed
    /// and added even when its address stays the same.
    pub fn diff(&self, to: &Self) -> Vec<LayoutChange> {
        let mut changes = Vec::new();
        for (id, region) in &self.regions {
            if to.regions.get(id) != Some(region) {
                changes.push(LayoutChange::Remove(*id));
            }
        }
        for (id, region) in &to.regions {
            if self.regions.get(id) != Some(region) {
                changes.push(LayoutChange::Add(*region));
            }
        }
        changes
    }

    pub fn regions(&self) -> impl Iterator<Item = &RamRegion> {
        self.regions.values()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum E820Kind {
    Ram,
    Reserved,
    Acpi,
}

/// Clips reserved/ACPI grants to populated RAM, cuts at every boundary, and
/// coalesces adjacent entries of the same kind. Boot payloads remain E820 RAM.
pub fn e820(layout: &MemoryLayout, ledger: &GpaLedger) -> Vec<(GpaRange, E820Kind)> {
    let mut regions: Vec<_> = layout.regions().collect();
    regions.sort_by_key(|r| r.range.start());
    let mut entries: Vec<(GpaRange, E820Kind)> = Vec::new();
    let mut append = |start: u64, end: u64, kind: E820Kind| {
        if start == end {
            return;
        }
        if let Some((previous, previous_kind)) = entries.last_mut()
            && *previous_kind == kind
            && previous.end().0 == start
        {
            *previous = GpaRange::new(previous.start(), end - previous.start().0).unwrap();
            return;
        }
        entries.push((
            GpaRange::new(GuestAddress(start), end - start).unwrap(),
            kind,
        ));
    };
    for region in regions {
        let mut cursor = region.range.start().0;
        for grant in ledger.grants() {
            let kind = match grant.owner {
                Owner::LegacyHole => E820Kind::Reserved,
                Owner::AcpiTables => E820Kind::Acpi,
                _ => continue,
            };
            if !region.range.overlaps(&grant.range) {
                continue;
            }
            let start = grant.range.start().0.max(region.range.start().0);
            let end = grant.range.end().0.min(region.range.end().0);
            append(cursor, start, E820Kind::Ram);
            append(start, end, kind);
            cursor = end;
        }
        append(cursor, region.range.end().0, E820Kind::Ram);
    }
    entries
}

/// Host policy, deliberately absent from serialized guest records.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Backing {
    AnonymousPrivate,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct SlotId(pub u32);

/// Pure slot allocator. Invalid or duplicate returns cannot grow its capacity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlotIds {
    free: BTreeSet<u32>,
    limit: u32,
}

impl SlotIds {
    pub fn new(limit: u32) -> Self {
        Self {
            free: (0..limit).collect(),
            limit,
        }
    }

    pub fn take(&self) -> Option<(Self, SlotId)> {
        let slot = *self.free.first()?;
        let mut next = self.clone();
        next.free.remove(&slot);
        Some((next, SlotId(slot)))
    }

    pub fn give_back(&self, slot: SlotId) -> Self {
        let mut next = self.clone();
        if slot.0 < self.limit {
            next.free.insert(slot.0);
        }
        next
    }
}

pub struct Backed {
    region: RegionId,
    mapping: Arc<GuestRegionMmap>,
}

/// A slot owns its mapping and a duplicated VM fd, independent of caller drop
/// order. Normal Drop deletes the slot before releasing the mapping. Only a
/// failed deletion retains one mapping reference as a last-resort safety measure.
pub struct Registered {
    backed: Backed,
    slot: SlotId,
    vm: Option<Arc<OwnedFd>>,
}

pub struct Failed<T> {
    pub unchanged: T,
    pub error: io::Error,
}

pub fn back(region: &RamRegion, backing: &Backing) -> io::Result<Backed> {
    if !region.range.start().0.is_multiple_of(PAGE_SIZE)
        || !region.range.len().get().is_multiple_of(PAGE_SIZE)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "RAM must be page-aligned",
        ));
    }
    let size = usize::try_from(region.range.len().get())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "RAM exceeds host usize"))?;
    let mapping = match backing {
        Backing::AnonymousPrivate => GuestRegionMmap::from_range(region.range.start(), size, None)
            .map_err(io::Error::other)?,
    };
    Ok(Backed {
        region: region.id,
        mapping: Arc::new(mapping),
    })
}

fn retain_vm(vm: &VmFd) -> io::Result<Arc<OwnedFd>> {
    // SAFETY: vm owns this descriptor throughout the borrow and duplication.
    let borrowed = unsafe { BorrowedFd::borrow_raw(vm.as_raw_fd()) };
    borrowed.try_clone_to_owned().map(Arc::new)
}

// kvm-ioctls does not expose its ioctl constant or cloning a VmFd. This ABI
// declaration lets RAII teardown use the retained OwnedFd without reopening KVM.
vmm_sys_util::ioctl_iow_nr!(
    set_user_memory_region,
    kvm_bindings::KVMIO,
    0x46,
    kvm_userspace_memory_region
);

fn delete_slot(vm: &OwnedFd, slot: SlotId) -> io::Result<()> {
    let region = kvm_userspace_memory_region {
        slot: slot.0,
        ..Default::default()
    };
    // SAFETY: the retained fd refers to this VM; size zero deletes the slot and
    // passes no userspace pointer. The mapping remains owned until success.
    let result =
        unsafe { vmm_sys_util::ioctl::ioctl_with_ref(vm, set_user_memory_region(), &region) };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

impl Backed {
    pub fn region(&self) -> RegionId {
        self.region
    }

    pub fn mapping(&self) -> &Arc<GuestRegionMmap> {
        &self.mapping
    }

    pub fn register(self, vm: &VmFd, slot: SlotId) -> Result<Registered, Failed<Backed>> {
        let owner = match retain_vm(vm) {
            Ok(owner) => owner,
            Err(error) => {
                return Err(Failed {
                    unchanged: self,
                    error,
                });
            }
        };
        self.register_owned(owner, slot)
    }

    fn register_owned(self, vm: Arc<OwnedFd>, slot: SlotId) -> Result<Registered, Failed<Backed>> {
        let region = kvm_userspace_memory_region {
            slot: slot.0,
            guest_phys_addr: self.mapping.start_addr().0,
            memory_size: self.mapping.len(),
            userspace_addr: self.mapping.as_ptr() as u64,
            flags: 0,
        };
        // SAFETY: Backed owns this mapping and Registered retains it for the
        // entire slot lifetime, including a failed deletion in Drop.
        let result = unsafe {
            vmm_sys_util::ioctl::ioctl_with_ref(vm.as_ref(), set_user_memory_region(), &region)
        };
        if result != 0 {
            return Err(Failed {
                unchanged: self,
                error: io::Error::last_os_error(),
            });
        }
        Ok(Registered {
            backed: self,
            slot,
            vm: Some(vm),
        })
    }
}

impl Registered {
    pub fn slot(&self) -> SlotId {
        self.slot
    }

    pub fn backed(&self) -> &Backed {
        &self.backed
    }

    fn delete(&mut self) -> io::Result<()> {
        if let Some(vm) = &self.vm {
            delete_slot(vm, self.slot)?;
            self.vm = None;
        }
        Ok(())
    }

    /// Terminal reclamation attempts deletion exactly once. On failure only
    /// one mapping reference is retained, not the registration or VM handle.
    fn reclaim(mut self) -> io::Result<()> {
        if let Err(error) = self.delete() {
            self.retain_after_failed_delete();
            return Err(error);
        }
        Ok(())
    }

    fn retain_after_failed_delete(&mut self) {
        // A vCPU fd can keep the VM alive after every VM fd closes. Without
        // successful deletion there is no safe lifetime bound for this mapping.
        std::mem::forget(Arc::clone(&self.backed.mapping));
        // This terminal path must not retry the ioctl in Drop or retain twice.
        self.vm = None;
    }

    /// Deletes from the original VM, not an accidentally supplied different VM.
    /// The borrowed argument is retained for compatibility with the shell API.
    pub fn unregister(mut self, _vm: &VmFd) -> Result<(Backed, SlotId), Failed<Registered>> {
        if let Err(error) = self.delete() {
            return Err(Failed {
                unchanged: self,
                error,
            });
        }
        let backed = Backed {
            region: self.backed.region,
            mapping: Arc::clone(&self.backed.mapping),
        };
        Ok((backed, self.slot))
    }
}

impl Drop for Registered {
    fn drop(&mut self) {
        if let Err(error) = self.delete() {
            self.retain_after_failed_delete();
            logger::error_unlimited!("failed to delete KVM memory slot {:?}: {error}", self.slot);
        }
    }
}

/// Device access capability. A load guard pins one consistent RAM generation.
#[derive(Clone)]
pub struct MemoryView(GuestMemoryAtomic<GuestMemoryMmap>);

impl MemoryView {
    pub fn memory(&self) -> GuestMemoryLoadGuard<GuestMemoryMmap> {
        self.0.memory()
    }
}

/// Process-local access handles, with no KVM slot deletion authority. Dropping
/// these handles only releases mapping and retained VM-fd references.
/// This is not a read-only snapshot lease or a cross-process mapping capability.
pub(crate) struct LocalMemoryHandles {
    view: MemoryView,
    vm: Arc<OwnedFd>,
}

impl LocalMemoryHandles {
    pub(crate) fn view(&self) -> MemoryView {
        self.view.clone()
    }
}

/// Exclusive cleanup authority for the original VM's slots. Every registration
/// retains its mapping and VM fd until deletion succeeds; local handles may be
/// dropped first. Ordinary Drop keeps Registered's safe, synchronous fallback.
/// The runtime must move this owner to a reclamation task for potentially slow
/// ioctls, not drop it on the main loop. This owner is never a post-handover local
/// release: mapping rebind and transfer of cleanup authority are not implemented.
#[must_use]
pub(crate) struct MemoryRegistrationOwner {
    realized: BTreeMap<RegionId, Registered>,
}

/// Reclamation results are data for the shell, independent of lifecycle facts.
#[derive(Debug, Default, PartialEq, Eq)]
#[must_use]
pub(crate) struct MemoryReclaimReport {
    pub(crate) errors: Vec<MemoryReclaimError>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct MemoryReclaimError {
    pub(crate) region: RegionId,
    pub(crate) slot: SlotId,
    pub(crate) message: String,
}

impl MemoryRegistrationOwner {
    /// Run on the shell's reclamation task after execution is quiesced. Attempt
    /// every slot in region-id order, including after earlier deletion failures.
    /// Failed slots keep exactly one mapping reference via Registered's fallback;
    /// stale MemoryViews remain valid regardless of deletion success or failure.
    pub(crate) fn reclaim(self) -> MemoryReclaimReport {
        let mut report = MemoryReclaimReport::default();
        for (region, registered) in self.realized {
            let slot = registered.slot;
            if let Err(error) = registered.reclaim() {
                report.errors.push(MemoryReclaimError {
                    region,
                    slot,
                    message: error.to_string(),
                });
            }
        }
        report
    }
}

/// An uncommitted, reversible ownership split. The source export must retain
/// this complete value until abort or a future real commit. Private fields keep
/// records, slot allocation and registrations paired with their original handles.
/// No transfer, mapping rebind, or execution authority is established by splitting.
#[must_use]
pub(crate) struct MemoryHandoverParts {
    local: LocalMemoryHandles,
    registrations: MemoryRegistrationOwner,
    map: AddressMap,
    ledger: GpaLedger,
    layout: MemoryLayout,
    slots: SlotIds,
}

impl MemoryHandoverParts {
    pub(crate) fn local(&self) -> &LocalMemoryHandles {
        &self.local
    }

    /// Abort by moving back the exact original resources, without replay,
    /// mapping allocation, KVM registration, or publication of a new generation.
    pub(crate) fn reassemble(self) -> GuestMemory {
        GuestMemory {
            map: self.map,
            ledger: self.ledger,
            layout: self.layout,
            realized: self.registrations.realized,
            slots: self.slots,
            view: self.local.view,
            vm: self.local.vm,
        }
    }

    /// Separate local release from normal registration reclamation. Consuming
    /// the reversible parts discards their records; this is not a handover commit
    /// or proof that the original VM no longer references these process mappings.
    pub(crate) fn into_owners(self) -> (LocalMemoryHandles, MemoryRegistrationOwner) {
        (self.local, self.registrations)
    }
}

/// Guest records and host realization. Realized ids equal layout ids; the
/// published view contains exactly those mappings. The original VM is retained.
pub struct GuestMemory {
    map: AddressMap,
    ledger: GpaLedger,
    layout: MemoryLayout,
    realized: BTreeMap<RegionId, Registered>,
    slots: SlotIds,
    view: MemoryView,
    vm: Arc<OwnedFd>,
}

impl GuestMemory {
    /// Build and restore share replay validation and realization. A failure
    /// drops already-created registrations, rolling back their KVM slots.
    pub fn realize(
        vm: &VmFd,
        map: AddressMap,
        ledger: GpaLedger,
        layout: &MemoryLayout,
        backing: &Backing,
    ) -> anyhow::Result<Self> {
        let map = AddressMap::replay(map.phys_bits, map.windows)?;
        let ledger = GpaLedger::replay(&map, ledger.grants.into_values())?;
        let changes = MemoryLayout::default().diff(layout);
        MemoryLayout::replay(&map, &changes)?;
        let limit = vm.check_extension_int(Cap::NrMemslots);
        ensure!(limit >= 0, "query KVM memory slot capacity failed");
        // As in kvm-ioctls, old kernels without this capability have 32 slots.
        let limit = if limit == 0 {
            32
        } else {
            u32::try_from(limit)?
        };
        ensure!(limit <= 1 << 16, "invalid KVM memory slot capacity {limit}");
        let mut memory = Self {
            map,
            ledger,
            layout: MemoryLayout::default(),
            realized: BTreeMap::new(),
            slots: SlotIds::new(limit),
            view: MemoryView(GuestMemoryAtomic::new(GuestMemoryMmap::new())),
            vm: retain_vm(vm)?,
        };
        for change in changes {
            memory.commit(vm, change, backing)?;
        }
        Ok(memory)
    }

    /// Atomically commits one change. All fallible preparation and the KVM
    /// ioctl precede publication; failure leaves records, slots and view intact.
    /// Removal retains old readers' Arcs, so no reader ever accesses unmapped RAM.
    /// The shell must quiesce vCPUs and coordinate devices before changing RAM.
    pub fn commit(
        &mut self,
        _vm: &VmFd,
        change: LayoutChange,
        backing: &Backing,
    ) -> anyhow::Result<()> {
        let layout = self.layout.apply(&self.map, &change)?;
        match change {
            LayoutChange::Add(region) => {
                let (slots, slot) = self.slots.take().context("no free KVM memory slots")?;
                let backed = back(&region, backing)?;
                let memory = self
                    .view
                    .memory()
                    .insert_region(Arc::clone(&backed.mapping))?;
                let guard = self
                    .view
                    .0
                    .lock()
                    .map_err(|_| anyhow::anyhow!("memory view lock poisoned"))?;
                let registered = backed
                    .register_owned(Arc::clone(&self.vm), slot)
                    .map_err(|failed| failed.error)?;
                self.realized.insert(region.id, registered);
                self.slots = slots;
                self.layout = layout;
                guard.replace(memory);
            }
            LayoutChange::Remove(id) => {
                let registered = self
                    .realized
                    .get_mut(&id)
                    .context("RAM realization missing")?;
                let (memory, _retained) = self.view.memory().remove_region(
                    registered.backed.mapping.start_addr(),
                    registered.backed.mapping.len(),
                )?;
                let guard = self
                    .view
                    .0
                    .lock()
                    .map_err(|_| anyhow::anyhow!("memory view lock poisoned"))?;
                // Keep the old generation published until deletion succeeds.
                // Unlike publish-then-rollback, failed commits are invisible to readers.
                registered.delete()?;
                let slot = registered.slot;
                self.realized.remove(&id);
                self.slots = self.slots.give_back(slot);
                self.layout = layout;
                guard.replace(memory);
            }
        }
        Ok(())
    }

    pub fn view(&self) -> MemoryView {
        self.view.clone()
    }

    pub fn record(&self) -> (&AddressMap, &GpaLedger, &MemoryLayout) {
        (&self.map, &self.ledger, &self.layout)
    }

    /// Only splits host-local ownership. AnonymousPrivate backing cannot yet
    /// support live handover: wire transport and mapping rebind remain future work.
    pub(crate) fn into_handover_parts(self) -> MemoryHandoverParts {
        MemoryHandoverParts {
            local: LocalMemoryHandles {
                view: self.view,
                vm: self.vm,
            },
            registrations: MemoryRegistrationOwner {
                realized: self.realized,
            },
            map: self.map,
            ledger: self.ledger,
            layout: self.layout,
            slots: self.slots,
        }
    }

    /// Explicit normal teardown for the runtime's reclamation task. Local handle
    /// release never unregisters slots; the separate owner attempts every delete.
    pub(crate) fn reclaim(self) -> MemoryReclaimReport {
        let (local, registrations) = self.into_handover_parts().into_owners();
        drop(local);
        registrations.reclaim()
    }
}

#[cfg(test)]
mod tests {
    use kvm_ioctls::Kvm;
    use vm_memory::{Bytes, GuestMemoryBackend};

    use super::*;

    fn range(start: u64, len: u64) -> GpaRange {
        GpaRange::new(GuestAddress(start), len).unwrap()
    }

    fn map(mib: u32, bits: u8) -> AddressMap {
        AddressMap::plan(
            &MapRequest {
                boot_ram: RamSize::from_mib(mib).unwrap(),
            },
            PhysBits::new(bits).unwrap(),
        )
        .unwrap()
    }

    fn hotplug_map() -> AddressMap {
        let mut windows = map(1, 36).windows().to_vec();
        windows.retain(|w| w.kind != WindowKind::PciMmio64);
        windows.insert(
            1,
            Window {
                kind: WindowKind::BootRam,
                range: range(2 * MIB, MIB),
            },
        );
        windows.extend([
            Window {
                kind: WindowKind::BootRam,
                range: range(4 * GIB, MIB),
            },
            Window {
                kind: WindowKind::HotplugRam,
                range: range(5 * GIB, 2 * MIB),
            },
            Window {
                kind: WindowKind::PciMmio64,
                range: range(5 * GIB + 2 * MIB, MIB),
            },
            Window {
                kind: WindowKind::HotplugRam,
                range: range(6 * GIB, 2 * MIB),
            },
            Window {
                kind: WindowKind::PciMmio64,
                range: range(7 * GIB, GIB),
            },
        ]);
        AddressMap::replay(PhysBits::new(36).unwrap(), windows).unwrap()
    }

    fn request(owner: Owner, size: u64, placement: Placement) -> GrantRequest {
        GrantRequest {
            owner,
            size: NonZeroU64::new(size).unwrap(),
            placement,
        }
    }

    fn region(id: u32, start: u64, len: u64) -> RamRegion {
        RamRegion {
            id: RegionId(id),
            range: range(start, len),
            role: if start < 1 << 32 {
                RegionRole::BootLow
            } else {
                RegionRole::BootHigh
            },
        }
    }

    fn kvm() -> Option<Kvm> {
        match Kvm::new() {
            Ok(kvm) => Some(kvm),
            Err(error) => {
                eprintln!("SKIP KVM memory test: /dev/kvm unavailable: {error}");
                None
            }
        }
    }

    #[test]
    fn ranges_sizes_and_widths_preserve_invariants() {
        assert!(GpaRange::new(GuestAddress(0), 0).is_none());
        assert!(GpaRange::new(GuestAddress(u64::MAX), 1).is_none());
        assert_eq!(range(u64::MAX - 1, 1).end(), GuestAddress(u64::MAX));
        assert!(range(0, 10).contains(&range(2, 8)));
        assert!(!range(0, 10).overlaps(&range(10, 1)));
        assert!(range(0, 10).overlaps(&range(9, 2)));
        assert!(RamSize::from_mib(0).is_none());
        assert_eq!(
            RamSize::from_mib(u32::MAX).unwrap().bytes().get(),
            u64::from(u32::MAX) * MIB
        );
        for bits in 0..=u8::MAX {
            assert_eq!(PhysBits::new(bits).is_some(), (32..=52).contains(&bits));
        }
    }

    #[test]
    fn map_plan_low_high_alignment_and_exhaustion() {
        let low = map(512, 32);
        assert_eq!(MemoryLayout::boot(&low).regions().count(), 1);
        assert_eq!(low.windows()[0].range, range(0, 512 * MIB));
        let high = map(3073, 36);
        let boot: Vec<_> = high
            .windows()
            .iter()
            .filter(|w| w.kind == WindowKind::BootRam)
            .collect();
        assert_eq!(boot.len(), 2);
        assert_eq!(boot[0].range, range(0, 3 * GIB));
        assert_eq!(boot[1].range, range(1 << 32, MIB));
        let pci = high
            .windows()
            .iter()
            .find(|w| w.kind == WindowKind::PciMmio64)
            .unwrap();
        assert_eq!(pci.range.start().0, 5 * GIB);
        assert_eq!(pci.range.end().0, 1 << 36);
        assert!(
            AddressMap::plan(
                &MapRequest {
                    boot_ram: RamSize::from_mib(3073).unwrap()
                },
                PhysBits::new(32).unwrap()
            )
            .is_err()
        );
        let full = map(64512, 36);
        assert!(
            !full
                .windows()
                .iter()
                .any(|w| w.kind == WindowKind::PciMmio64)
        );
    }

    #[test]
    fn map_replay_is_strict_and_never_replans() {
        let original = map(4096, 36);
        assert_eq!(
            AddressMap::replay(original.phys_bits(), original.windows().to_vec()),
            Ok(original.clone())
        );
        let mut windows = original.windows().to_vec();
        windows.swap(0, 1);
        assert!(AddressMap::replay(original.phys_bits(), windows).is_err());
        let mut windows = original.windows().to_vec();
        windows[1].range = range(x86_64::MMIO32_START - PAGE_SIZE, PAGE_SIZE * 2);
        assert!(AddressMap::replay(original.phys_bits(), windows).is_err());
        let mut windows = original.windows().to_vec();
        windows[3].range = range(x86_64::IOAPIC_START + PAGE_SIZE, PAGE_SIZE);
        assert!(AddressMap::replay(original.phys_bits(), windows).is_err());
        let mut windows = original.windows().to_vec();
        windows.remove(3);
        assert!(AddressMap::replay(original.phys_bits(), windows).is_err());
        assert!(
            AddressMap::replay(PhysBits::new(32).unwrap(), original.windows().to_vec()).is_err()
        );
        let mut windows = map(1, 36).windows().to_vec();
        windows[0].range = range(1, MIB - 1);
        assert!(AddressMap::replay(PhysBits::new(36).unwrap(), windows).is_err());
        let mut windows = map(1, 36).windows().to_vec();
        windows.insert(
            0,
            Window {
                kind: WindowKind::BootRam,
                range: range(0, PAGE_SIZE),
            },
        );
        assert!(AddressMap::replay(PhysBits::new(36).unwrap(), windows).is_err());
    }

    #[test]
    fn fragmented_maps_and_layouts_are_not_two_static_regions() {
        let mut windows = map(8, 36).windows().to_vec();
        windows.remove(0);
        for index in (0..4).rev() {
            windows.insert(
                0,
                Window {
                    kind: WindowKind::BootRam,
                    range: range(index * 2 * MIB, MIB),
                },
            );
        }
        let map = AddressMap::replay(PhysBits::new(36).unwrap(), windows).unwrap();
        let layout = MemoryLayout::boot(&map);
        assert_eq!(layout.regions().count(), 4);
        assert_eq!(
            MemoryLayout::replay(&map, &MemoryLayout::default().diff(&layout)),
            Ok(layout)
        );
        assert!(
            map.window_of(&range(MIB - PAGE_SIZE, PAGE_SIZE * 2))
                .is_none()
        );
    }

    #[test]
    fn boot_populates_only_recorded_boot_windows() {
        let map = hotplug_map();
        let layout = MemoryLayout::boot(&map);
        assert_eq!(
            layout.regions().copied().collect::<Vec<_>>(),
            vec![
                region(0, 0, MIB),
                region(1, 2 * MIB, MIB),
                region(2, 4 * GIB, MIB),
            ]
        );
        assert_eq!(
            MemoryLayout::replay(&map, &MemoryLayout::default().diff(&layout)),
            Ok(layout.clone())
        );
        for window in map
            .windows()
            .iter()
            .filter(|w| w.kind == WindowKind::HotplugRam)
        {
            assert!(!layout.regions().any(|r| r.range.overlaps(&window.range)));
        }
    }

    #[test]
    fn hotplug_changes_and_records_preserve_sparse_ids_and_windows() {
        let map = hotplug_map();
        let boot = MemoryLayout::boot(&map);
        let first = RamRegion {
            role: RegionRole::Hotplug,
            ..region(u32::MAX, 5 * GIB + PAGE_SIZE, 2 * PAGE_SIZE)
        };
        let second = RamRegion {
            role: RegionRole::Hotplug,
            ..region(9, 6 * GIB, PAGE_SIZE)
        };
        let moved = RamRegion {
            range: range(6 * GIB + 2 * PAGE_SIZE, 2 * PAGE_SIZE),
            ..first
        };
        let changes = vec![
            LayoutChange::Add(first),
            LayoutChange::Add(second),
            LayoutChange::Remove(first.id),
            LayoutChange::Add(moved),
        ];
        let mut layout = boot.clone();
        for change in &changes {
            layout = layout.apply(&map, change).unwrap();
        }
        assert_eq!(
            layout.regions().copied().collect::<Vec<_>>(),
            vec![
                region(0, 0, MIB),
                region(1, 2 * MIB, MIB),
                region(2, 4 * GIB, MIB),
                second,
                moved,
            ]
        );
        let mut history = MemoryLayout::default().diff(&boot);
        history.extend_from_slice(&changes);
        assert_eq!(MemoryLayout::replay(&map, &history), Ok(layout.clone()));
        assert_eq!(
            boot.diff(&layout),
            vec![LayoutChange::Add(second), LayoutChange::Add(moved)]
        );

        let json = serde_json::to_string(&(map.clone(), layout.clone(), history)).unwrap();
        let (recorded_map, recorded_layout, recorded_changes): (
            AddressMap,
            MemoryLayout,
            Vec<LayoutChange>,
        ) = serde_json::from_str(&json).unwrap();
        assert_eq!(recorded_map, map);
        assert_eq!(recorded_layout, layout);
        assert_eq!(
            MemoryLayout::replay(&recorded_map, &recorded_changes),
            Ok(layout.clone())
        );
        assert_eq!(
            MemoryLayout::replay(
                &recorded_map,
                &MemoryLayout::default().diff(&recorded_layout)
            ),
            Ok(layout.clone())
        );
        assert_eq!(
            serde_json::to_string(&(recorded_map, recorded_layout, recorded_changes)).unwrap(),
            json
        );

        for change in layout.diff(&boot) {
            layout = layout.apply(&map, &change).unwrap();
        }
        assert_eq!(layout, boot);
        assert_eq!(map, hotplug_map());
    }

    #[test]
    fn layout_roles_cannot_cross_windows_or_overlap_hotplug_ram() {
        let map = hotplug_map();
        let empty = MemoryLayout::default();
        for window in map.windows() {
            let expected_role = match window.kind {
                WindowKind::BootRam if window.range.end().0 <= x86_64::MMIO32_START => {
                    Some(RegionRole::BootLow)
                }
                WindowKind::BootRam => Some(RegionRole::BootHigh),
                WindowKind::HotplugRam => Some(RegionRole::Hotplug),
                _ => None,
            };
            for role in [
                RegionRole::BootLow,
                RegionRole::BootHigh,
                RegionRole::Hotplug,
            ] {
                let region = RamRegion {
                    id: RegionId(42),
                    role,
                    range: window.range,
                };
                let result = empty.apply(&map, &LayoutChange::Add(region));
                if Some(role) == expected_role {
                    assert!(result.is_ok(), "{region:?} in {window:?}");
                } else {
                    assert_eq!(result, Err(LayoutError::OutsideWindow(region)));
                }
            }
        }
        for range in [
            range(5 * GIB - PAGE_SIZE, 2 * PAGE_SIZE),
            range(5 * GIB + 2 * MIB - PAGE_SIZE, 2 * PAGE_SIZE),
            range(6 * GIB + 2 * MIB - PAGE_SIZE, 2 * PAGE_SIZE),
            range(5 * GIB, GIB + PAGE_SIZE),
        ] {
            let region = RamRegion {
                id: RegionId(42),
                role: RegionRole::Hotplug,
                range,
            };
            assert_eq!(
                empty.apply(&map, &LayoutChange::Add(region)),
                Err(LayoutError::OutsideWindow(region))
            );
        }
        let boot = MemoryLayout::boot(&map);
        let hotplug = RamRegion {
            role: RegionRole::Hotplug,
            ..region(42, 5 * GIB, 2 * PAGE_SIZE)
        };
        let layout = boot.apply(&map, &LayoutChange::Add(hotplug)).unwrap();
        let overlap = RamRegion {
            id: RegionId(99),
            range: range(5 * GIB + PAGE_SIZE, PAGE_SIZE),
            ..hotplug
        };
        assert_eq!(
            layout.apply(&map, &LayoutChange::Add(overlap)),
            Err(LayoutError::Overlaps {
                region: overlap,
                existing: hotplug.id
            })
        );
        assert_eq!(
            layout.apply(&map, &LayoutChange::Add(hotplug)),
            Err(LayoutError::DuplicateId(hotplug.id))
        );
        let unaligned = RamRegion {
            range: range(5 * GIB + 1, PAGE_SIZE),
            ..overlap
        };
        assert_eq!(
            layout.apply(&map, &LayoutChange::Add(unaligned)),
            Err(LayoutError::Unaligned(unaligned))
        );
        assert_eq!(boot, MemoryLayout::boot(&map));
    }

    #[test]
    fn ledger_fixed_overlap_overflow_and_replay() {
        let map = map(16, 36);
        let empty = GpaLedger::default();
        let (ledger, grant) = empty
            .grant(
                &map,
                &request(
                    Owner::Kernel,
                    PAGE_SIZE,
                    Placement::Fixed(GuestAddress(MIB)),
                ),
            )
            .unwrap();
        assert!(matches!(
            ledger.grant(
                &map,
                &request(
                    Owner::Initrd,
                    PAGE_SIZE,
                    Placement::Fixed(GuestAddress(MIB))
                )
            ),
            Err(GrantError::Overlaps { .. })
        ));
        assert!(matches!(
            ledger.grant(
                &map,
                &request(
                    Owner::Kernel,
                    PAGE_SIZE,
                    Placement::Fixed(GuestAddress(x86_64::ECAM_START))
                )
            ),
            Err(GrantError::OutsideWindow(_))
        ));
        assert!(matches!(
            ledger.grant(
                &map,
                &request(Owner::Kernel, 2, Placement::Fixed(GuestAddress(u64::MAX)))
            ),
            Err(GrantError::NoSpace(_))
        ));
        assert_eq!(
            GpaLedger::replay(&map, ledger.grants().cloned()),
            Ok(ledger.clone())
        );
        assert!(GpaLedger::replay(&map, [grant.clone(), grant]).is_err());
        assert_eq!(empty.grants().count(), 0);
        assert_eq!(ledger.grants().count(), 1);
        assert!(
            empty
                .grant(
                    &map,
                    &request(
                        Owner::LegacyHole,
                        PAGE_SIZE,
                        Placement::Fixed(GuestAddress(0))
                    )
                )
                .is_err()
        );
    }

    #[test]
    fn ledger_first_fit_highest_fit_and_alignment() {
        let map = map(4096, 36);
        let (ledger, _) = GpaLedger::default()
            .grant(
                &map,
                &request(Owner::BootInfo, 3, Placement::Fixed(GuestAddress(0))),
            )
            .unwrap();
        let (ledger, _) = ledger
            .grant(
                &map,
                &request(
                    Owner::Kernel,
                    PAGE_SIZE,
                    Placement::Fixed(GuestAddress(PAGE_SIZE * 2)),
                ),
            )
            .unwrap();
        let (_, grant) = ledger
            .grant(
                &map,
                &request(
                    Owner::Cmdline,
                    PAGE_SIZE,
                    Placement::Anywhere {
                        align: PAGE_SIZE,
                        top_down: false,
                    },
                ),
            )
            .unwrap();
        assert_eq!(grant.range.start(), GuestAddress(PAGE_SIZE));
        let (ledger, grant) = ledger
            .grant(
                &map,
                &request(
                    Owner::Initrd,
                    PAGE_SIZE,
                    Placement::Anywhere {
                        align: PAGE_SIZE,
                        top_down: true,
                    },
                ),
            )
            .unwrap();
        assert_eq!(grant.range.start().0, 5 * GIB - PAGE_SIZE);
        let (_, grant) = ledger
            .grant(
                &map,
                &request(
                    Owner::AcpiTables,
                    PAGE_SIZE,
                    Placement::Anywhere {
                        align: PAGE_SIZE,
                        top_down: true,
                    },
                ),
            )
            .unwrap();
        assert_eq!(grant.range.start().0, 5 * GIB - 2 * PAGE_SIZE);
        for align in [0, 3, u64::MAX] {
            assert!(
                ledger
                    .grant(
                        &map,
                        &request(
                            Owner::Cmdline,
                            1,
                            Placement::Anywhere {
                                align,
                                top_down: false
                            }
                        )
                    )
                    .is_err()
            );
        }
        assert!(
            ledger
                .grant(
                    &map,
                    &request(
                        Owner::Cmdline,
                        u64::MAX,
                        Placement::Anywhere {
                            align: 1 << 63,
                            top_down: true
                        }
                    )
                )
                .is_err()
        );
        let replayed = GpaLedger::replay(
            &map,
            ledger
                .grants()
                .cloned()
                .collect::<Vec<_>>()
                .into_iter()
                .rev(),
        )
        .unwrap();
        assert_eq!(ledger, replayed);
    }

    #[test]
    fn ledger_placement_matches_exhaustive_small_domain() {
        let mut windows = map(1, 36).windows().to_vec();
        windows[0].range = range(0, 4 * PAGE_SIZE);
        let map = AddressMap::replay(PhysBits::new(36).unwrap(), windows).unwrap();
        for mask in 0..16 {
            let grants = (0..4)
                .filter(|page| mask & (1 << page) != 0)
                .map(|page| Grant {
                    owner: Owner::Kernel,
                    range: range(page * PAGE_SIZE, PAGE_SIZE),
                });
            let ledger = GpaLedger::replay(&map, grants).unwrap();
            for pages in 1..=4 {
                for align in [PAGE_SIZE, 2 * PAGE_SIZE, 4 * PAGE_SIZE] {
                    for top_down in [false, true] {
                        let size = pages * PAGE_SIZE;
                        let candidates: Vec<_> = (0..=4 * PAGE_SIZE - size)
                            .step_by(PAGE_SIZE as usize)
                            .filter(|start| start.is_multiple_of(align))
                            .filter(|start| {
                                !ledger
                                    .grants()
                                    .any(|g| g.range.overlaps(&range(*start, size)))
                            })
                            .collect();
                        let expected = if top_down {
                            candidates.last()
                        } else {
                            candidates.first()
                        };
                        let allocated = ledger.grant(
                            &map,
                            &request(Owner::Initrd, size, Placement::Anywhere { align, top_down }),
                        );
                        assert_eq!(
                            allocated.as_ref().ok().map(|(_, g)| g.range.start().0),
                            expected.copied(),
                            "mask={mask} pages={pages} align={align} top_down={top_down}"
                        );
                        if let Ok((next, _)) = allocated {
                            assert_eq!(GpaLedger::replay(&map, next.grants().cloned()), Ok(next));
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn layout_apply_diff_replay_and_validation() {
        let map = map(16, 36);
        let first = MemoryLayout::replay(
            &map,
            &[
                LayoutChange::Add(region(9, 0, PAGE_SIZE)),
                LayoutChange::Add(region(2, MIB, PAGE_SIZE)),
            ],
        )
        .unwrap();
        assert!(matches!(
            first.apply(&map, &LayoutChange::Add(region(9, 2 * MIB, PAGE_SIZE))),
            Err(LayoutError::DuplicateId(_))
        ));
        assert!(matches!(
            first.apply(&map, &LayoutChange::Add(region(10, 0, PAGE_SIZE))),
            Err(LayoutError::Overlaps { .. })
        ));
        assert!(matches!(
            first.apply(&map, &LayoutChange::Remove(RegionId(3))),
            Err(LayoutError::UnknownId(_))
        ));
        assert!(matches!(
            first.apply(&map, &LayoutChange::Add(region(10, 1, PAGE_SIZE))),
            Err(LayoutError::Unaligned(_))
        ));
        let mut wrong_role = region(10, 2 * MIB, PAGE_SIZE);
        wrong_role.role = RegionRole::BootHigh;
        assert!(matches!(
            first.apply(&map, &LayoutChange::Add(wrong_role)),
            Err(LayoutError::OutsideWindow(_))
        ));
        let second = MemoryLayout::replay(
            &map,
            &[
                LayoutChange::Add(region(9, MIB, PAGE_SIZE)),
                LayoutChange::Add(region(2, 0, PAGE_SIZE)),
            ],
        )
        .unwrap();
        let changes = first.diff(&second);
        assert_eq!(
            &changes[..2],
            &[
                LayoutChange::Remove(RegionId(2)),
                LayoutChange::Remove(RegionId(9))
            ]
        );
        let mut replayed = first.clone();
        for change in &changes {
            replayed = replayed.apply(&map, change).unwrap();
        }
        assert_eq!(replayed, second);
        assert!(first.diff(&first).is_empty());
        assert_eq!(
            MemoryLayout::replay(&map, &MemoryLayout::default().diff(&second)),
            Ok(second)
        );
    }

    #[test]
    fn e820_cuts_grants_across_regions_and_preserves_gaps() {
        let map = map(4, 36);
        let layout = MemoryLayout::replay(
            &map,
            &[
                LayoutChange::Add(region(7, 0, MIB)),
                LayoutChange::Add(region(1, MIB, MIB)),
                LayoutChange::Add(region(2, 3 * MIB, MIB)),
            ],
        )
        .unwrap();
        let ledger = GpaLedger::replay(
            &map,
            [
                Grant {
                    owner: Owner::LegacyHole,
                    range: legacy_range(),
                },
                Grant {
                    owner: Owner::AcpiTables,
                    range: range(2 * MIB - PAGE_SIZE, 2 * PAGE_SIZE),
                },
                Grant {
                    owner: Owner::Kernel,
                    range: range(3 * MIB, PAGE_SIZE),
                },
            ],
        )
        .unwrap();
        assert_eq!(
            e820(&layout, &ledger),
            vec![
                (range(0, x86_64::LEGACY_HOLE_START), E820Kind::Ram),
                (legacy_range(), E820Kind::Reserved),
                (range(MIB, MIB - PAGE_SIZE), E820Kind::Ram),
                (range(2 * MIB - PAGE_SIZE, PAGE_SIZE), E820Kind::Acpi),
                (range(3 * MIB, MIB), E820Kind::Ram),
            ]
        );
        let layout = MemoryLayout::replay(
            &map,
            &[
                LayoutChange::Add(region(0, 0, MIB)),
                LayoutChange::Add(region(1, MIB, MIB)),
            ],
        )
        .unwrap();
        let ledger = GpaLedger::replay(
            &map,
            [Grant {
                owner: Owner::AcpiTables,
                range: range(MIB - PAGE_SIZE, 2 * PAGE_SIZE),
            }],
        )
        .unwrap();
        assert_eq!(
            e820(&layout, &ledger),
            vec![
                (range(0, MIB - PAGE_SIZE), E820Kind::Ram),
                (range(MIB - PAGE_SIZE, 2 * PAGE_SIZE), E820Kind::Acpi),
                (range(MIB + PAGE_SIZE, MIB - PAGE_SIZE), E820Kind::Ram),
            ]
        );
    }

    #[test]
    fn records_round_trip_and_invalid_scalars_are_rejected() {
        assert_eq!(
            serde_json::to_string(&range(16, 32)).unwrap(),
            "{\"start\":16,\"len\":32}"
        );
        assert!(serde_json::from_str::<GpaRange>("{\"start\":0,\"len\":0}").is_err());
        assert!(
            serde_json::from_str::<GpaRange>("{\"start\":18446744073709551615,\"len\":1}").is_err()
        );
        assert!(serde_json::from_str::<RamSize>("0").is_err());
        assert!(serde_json::from_str::<RamSize>("1234").is_err());
        assert!(serde_json::from_str::<PhysBits>("53").is_err());
        assert!(
            serde_json::from_str::<GrantRequest>(
                "{\"owner\":\"Kernel\",\"size\":0,\"placement\":{\"Fixed\":0}}"
            )
            .is_err()
        );
        let map = map(4, 36);
        let mut invalid_map = serde_json::to_value(&map).unwrap();
        invalid_map["windows"][0]["range"]["len"] = serde_json::json!(4 * GIB);
        assert!(serde_json::from_value::<AddressMap>(invalid_map).is_err());
        let layout = MemoryLayout::boot(&map);
        let (ledger, _) = GpaLedger::default()
            .grant(
                &map,
                &request(
                    Owner::Kernel,
                    PAGE_SIZE,
                    Placement::Fixed(GuestAddress(MIB)),
                ),
            )
            .unwrap();
        let json = serde_json::to_string(&(map.clone(), ledger.clone(), layout.clone())).unwrap();
        let (restored_map, restored_ledger, restored_layout): (
            AddressMap,
            GpaLedger,
            MemoryLayout,
        ) = serde_json::from_str(&json).unwrap();
        let restored_map =
            AddressMap::replay(restored_map.phys_bits(), restored_map.windows().to_vec()).unwrap();
        assert_eq!(restored_map, map);
        assert_eq!(
            GpaLedger::replay(&restored_map, restored_ledger.grants().cloned()).unwrap(),
            ledger
        );
        assert_eq!(
            MemoryLayout::replay(
                &restored_map,
                &MemoryLayout::default().diff(&restored_layout)
            )
            .unwrap(),
            layout
        );
        assert!(
            serde_json::from_str::<GpaLedger>(
                &serde_json::to_string(&vec![ledger.grants().next().unwrap(); 2]).unwrap()
            )
            .is_err()
        );
        assert!(
            serde_json::from_str::<MemoryLayout>(
                &serde_json::to_string(&vec![region(1, 0, PAGE_SIZE); 2]).unwrap()
            )
            .is_err()
        );
    }

    #[test]
    fn slots_are_bounded_and_reusable() {
        assert!(SlotIds::new(0).take().is_none());
        let slots = SlotIds::new(2);
        let (slots, first) = slots.take().unwrap();
        let (slots, second) = slots.take().unwrap();
        assert_eq!(first, SlotId(0));
        assert_eq!(second, SlotId(1));
        assert!(slots.take().is_none());
        assert_eq!(slots.give_back(SlotId(2)), slots);
        let slots = slots.give_back(first);
        assert_eq!(slots.give_back(first), slots);
        assert_eq!(slots.take().unwrap().1, first);
    }

    #[test]
    fn anonymous_backing_and_old_views_retain_mappings() {
        let backed = back(&region(0, 0, PAGE_SIZE), &Backing::AnonymousPrivate).unwrap();
        assert_eq!(
            backed.mapping.flags() & libc::MAP_PRIVATE,
            libc::MAP_PRIVATE
        );
        let weak = Arc::downgrade(&backed.mapping);
        let memory = GuestMemoryMmap::from_arc_regions(vec![Arc::clone(&backed.mapping)]).unwrap();
        let view = MemoryView(GuestMemoryAtomic::new(memory));
        let old = view.memory();
        view.0.lock().unwrap().replace(GuestMemoryMmap::new());
        drop(backed);
        old.write_slice(&[42], GuestAddress(0)).unwrap();
        assert_eq!(old.read_obj::<u8>(GuestAddress(0)).unwrap(), 42);
        assert!(weak.upgrade().is_some());
        assert_eq!(view.memory().num_regions(), 0);
        drop(old);
        assert!(weak.upgrade().is_none());
        assert!(back(&region(0, 1, PAGE_SIZE), &Backing::AnonymousPrivate).is_err());
    }

    #[test]
    fn kvm_replays_four_regions_and_vcpu_reads_the_mapping() {
        let Some(kvm) = kvm() else {
            return;
        };
        let vm = kvm.create_vm().unwrap();
        let map = map(1, 36);
        let layout = MemoryLayout::replay(
            &map,
            &[
                LayoutChange::Add(region(9, 0, PAGE_SIZE)),
                LayoutChange::Add(region(2, PAGE_SIZE, PAGE_SIZE)),
                LayoutChange::Add(region(7, 2 * PAGE_SIZE, PAGE_SIZE)),
                LayoutChange::Add(region(1, 3 * PAGE_SIZE, PAGE_SIZE)),
            ],
        )
        .unwrap();
        let record =
            serde_json::to_vec(&(map.clone(), GpaLedger::default(), layout.clone())).unwrap();
        let (recorded_map, ledger, recorded_layout): (AddressMap, GpaLedger, MemoryLayout) =
            serde_json::from_slice(&record).unwrap();
        let memory = GuestMemory::realize(
            &vm,
            recorded_map,
            ledger,
            &recorded_layout,
            &Backing::AnonymousPrivate,
        )
        .unwrap();
        assert_eq!(memory.record().0, &map);
        assert_eq!(memory.record().2, &layout);
        assert_eq!(memory.view().memory().num_regions(), 4);
        // Real-mode code: mov al, [0x3000]; out 0x80, al; hlt.
        memory
            .view()
            .memory()
            .write_slice(&[0xa0, 0x00, 0x30, 0xe6, 0x80, 0xf4], GuestAddress(0))
            .unwrap();
        memory
            .view()
            .memory()
            .write_slice(&[0x5a], GuestAddress(3 * PAGE_SIZE))
            .unwrap();
        let mut vcpu = vm.create_vcpu(0).unwrap();
        let mut sregs = vcpu.get_sregs().unwrap();
        sregs.cs.base = 0;
        sregs.cs.selector = 0;
        sregs.ds.base = 0;
        sregs.ds.selector = 0;
        vcpu.set_sregs(&sregs).unwrap();
        vcpu.set_regs(&kvm_bindings::kvm_regs {
            rip: 0,
            rflags: 2,
            ..Default::default()
        })
        .unwrap();
        match vcpu.run().unwrap() {
            kvm_ioctls::VcpuExit::IoOut(port, bytes) => {
                assert_eq!(port, 0x80);
                assert_eq!(bytes, &[0x5a]);
            }
            exit => panic!("unexpected memory test exit: {exit:?}"),
        }
        assert!(matches!(vcpu.run().unwrap(), kvm_ioctls::VcpuExit::Hlt));
        let mappings: Vec<_> = memory
            .realized
            .values()
            .map(|r| Arc::downgrade(&r.backed.mapping))
            .collect();
        // A live vCPU fd keeps the VM alive. Dropping GuestMemory must still
        // delete all slots and free all mappings without relying on VM close.
        drop(memory);
        assert!(mappings.iter().all(|mapping| mapping.upgrade().is_none()));
        drop(vcpu);
    }

    #[test]
    fn kvm_hotplug_commit_replay_and_remove_preserve_views() {
        let Some(kvm) = kvm() else {
            return;
        };
        let vm = kvm.create_vm().unwrap();
        let map = hotplug_map();
        let boot = MemoryLayout::boot(&map);
        let backing = Backing::AnonymousPrivate;
        let mut memory =
            GuestMemory::realize(&vm, map.clone(), GpaLedger::default(), &boot, &backing).unwrap();
        let view = memory.view();
        let before_add = view.memory();
        let initial_view = view.memory().into_inner();
        let initial_slots = memory.slots.clone();
        let hotplug = RamRegion {
            role: RegionRole::Hotplug,
            ..region(u32::MAX, 5 * GIB + PAGE_SIZE, 2 * PAGE_SIZE)
        };
        assert_eq!(memory.record().2, &boot);
        assert_eq!(before_add.num_regions(), 3);
        assert!(before_add.find_region(hotplug.range.start()).is_none());

        let external = back(&hotplug, &backing)
            .unwrap()
            .register(&vm, SlotId(10))
            .unwrap_or_else(|f| panic!("{}", f.error));
        assert!(
            memory
                .commit(&vm, LayoutChange::Add(hotplug), &backing)
                .is_err()
        );
        assert_eq!(memory.record().0, &map);
        assert_eq!(memory.record().2, &boot);
        assert_eq!(memory.slots, initial_slots);
        assert!(Arc::ptr_eq(&initial_view, &view.memory().into_inner()));
        drop(external);

        memory
            .commit(&vm, LayoutChange::Add(hotplug), &backing)
            .unwrap();
        assert_eq!(memory.record().0, &map);
        assert_eq!(
            memory.record().2,
            &boot.apply(&map, &LayoutChange::Add(hotplug)).unwrap()
        );
        assert_eq!(view.memory().num_regions(), 4);
        assert!(before_add.find_region(hotplug.range.start()).is_none());

        let exercise = |vm: &VmFd, memory: &GuestMemory| {
            let current = memory.view.memory();
            assert!(current.check_range(hotplug.range.start(), hotplug.range.len().get() as usize));
            assert!(current.find_region(GuestAddress(5 * GIB)).is_none());
            assert!(current.find_region(hotplug.range.end()).is_none());
            let last = GuestAddress(hotplug.range.end().0 - 1);
            current.write_slice(&[0x5a], hotplug.range.start()).unwrap();
            current.write_slice(&[0], last).unwrap();
            for (address, entry) in [
                (PAGE_SIZE, (2 * PAGE_SIZE) | 3),
                (2 * PAGE_SIZE, (3 * PAGE_SIZE) | 3),
                (3 * PAGE_SIZE, 0x83),
                (3 * PAGE_SIZE + 8, (4 * PAGE_SIZE) | 3),
                (4 * PAGE_SIZE, hotplug.range.start().0 | 3),
                (4 * PAGE_SIZE + 8, (hotplug.range.start().0 + PAGE_SIZE) | 3),
            ] {
                current.write_obj(entry, GuestAddress(address)).unwrap();
            }
            // Long-mode code reads the first byte via RBX and writes the last via RSI.
            current
                .write_slice(
                    &[
                        0x8a, 0x03, 0xe6, 0x80, 0xfe, 0xc0, 0x88, 0x06, 0x8a, 0x06, 0xe6, 0x80,
                        0xf4,
                    ],
                    GuestAddress(0),
                )
                .unwrap();
            let mut vcpu = vm.create_vcpu(0).unwrap();
            vcpu.set_cpuid2(
                &kvm.get_supported_cpuid(kvm_bindings::KVM_MAX_CPUID_ENTRIES)
                    .unwrap(),
            )
            .unwrap();
            let mut sregs = vcpu.get_sregs().unwrap();
            sregs.cs = kvm_bindings::kvm_segment {
                base: 0,
                limit: u32::MAX,
                selector: 8,
                type_: 11,
                present: 1,
                s: 1,
                l: 1,
                g: 1,
                ..Default::default()
            };
            let data = kvm_bindings::kvm_segment {
                selector: 16,
                type_: 3,
                l: 0,
                db: 1,
                ..sregs.cs
            };
            sregs.ds = data;
            sregs.es = data;
            sregs.ss = data;
            sregs.cr0 = (1 << 31) | 1;
            sregs.cr3 = PAGE_SIZE;
            sregs.cr4 = 1 << 5;
            sregs.efer = (1 << 8) | (1 << 10);
            vcpu.set_sregs(&sregs).unwrap();
            vcpu.set_regs(&kvm_bindings::kvm_regs {
                rip: 0,
                rbx: 2 * MIB,
                rsi: 2 * MIB + hotplug.range.len().get() - 1,
                rflags: 2,
                ..Default::default()
            })
            .unwrap();
            for expected in [0x5a, 0x5b] {
                match vcpu.run().unwrap() {
                    kvm_ioctls::VcpuExit::IoOut(port, bytes) => {
                        assert_eq!(port, 0x80);
                        assert_eq!(bytes, &[expected]);
                    }
                    exit => panic!("unexpected hotplug memory test exit: {exit:?}"),
                }
            }
            assert!(matches!(vcpu.run().unwrap(), kvm_ioctls::VcpuExit::Hlt));
            assert_eq!(current.read_obj::<u8>(last).unwrap(), 0x5b);
        };
        exercise(&vm, &memory);

        let record = serde_json::to_vec(&memory.record()).unwrap();
        let (recorded_map, ledger, recorded_layout): (AddressMap, GpaLedger, MemoryLayout) =
            serde_json::from_slice(&record).unwrap();
        assert_eq!(recorded_map, map);
        assert_eq!(
            MemoryLayout::replay(
                &recorded_map,
                &MemoryLayout::default().diff(&recorded_layout)
            ),
            Ok(recorded_layout.clone())
        );
        let restored_vm = kvm.create_vm().unwrap();
        let restored = GuestMemory::realize(
            &restored_vm,
            recorded_map,
            ledger,
            &recorded_layout,
            &backing,
        )
        .unwrap();
        assert_eq!(restored.record(), memory.record());
        exercise(&restored_vm, &restored);
        drop(restored);

        let old = view.memory();
        let weak = Arc::downgrade(&memory.realized[&hotplug.id].backed.mapping);
        let slot = memory.realized[&hotplug.id].slot;
        memory
            .commit(&vm, LayoutChange::Remove(hotplug.id), &backing)
            .unwrap();
        assert_eq!(memory.record().0, &map);
        assert_eq!(memory.record().2, &boot);
        assert_eq!(memory.slots, initial_slots);
        assert_eq!(view.memory().num_regions(), 3);
        assert!(view.memory().find_region(hotplug.range.start()).is_none());
        old.write_slice(&[0x7b], hotplug.range.start()).unwrap();
        assert_eq!(old.read_obj::<u8>(hotplug.range.start()).unwrap(), 0x7b);
        assert!(weak.upgrade().is_some());
        drop(old);
        assert!(weak.upgrade().is_none());
        drop(
            back(&hotplug, &backing)
                .unwrap()
                .register(&vm, slot)
                .unwrap_or_else(|f| panic!("{}", f.error)),
        );
    }

    #[test]
    fn kvm_registration_unregister_and_drop_are_safe() {
        let Some(kvm) = kvm() else {
            return;
        };
        let vm = kvm.create_vm().unwrap();
        let backed = back(&region(0, 0, PAGE_SIZE), &Backing::AnonymousPrivate).unwrap();
        let weak = Arc::downgrade(&backed.mapping);
        let registered = backed
            .register(&vm, SlotId(0))
            .unwrap_or_else(|f| panic!("{}", f.error));
        let (backed, slot) = registered
            .unregister(&vm)
            .unwrap_or_else(|f| panic!("{}", f.error));
        let registered = backed
            .register(&vm, slot)
            .unwrap_or_else(|f| panic!("{}", f.error));
        drop(registered);
        assert!(weak.upgrade().is_none());
        let registered = back(&region(1, 0, PAGE_SIZE), &Backing::AnonymousPrivate)
            .unwrap()
            .register(&vm, slot)
            .unwrap_or_else(|f| panic!("{}", f.error));
        let weak = Arc::downgrade(&registered.backed.mapping);
        drop(vm);
        drop(registered);
        assert!(weak.upgrade().is_none());
    }

    #[test]
    fn kvm_commit_failure_rolls_back_records_slots_and_view() {
        let Some(kvm) = kvm() else {
            return;
        };
        let vm = kvm.create_vm().unwrap();
        let map = map(4, 36);
        let initial =
            MemoryLayout::replay(&map, &[LayoutChange::Add(region(0, 0, PAGE_SIZE))]).unwrap();
        let mut memory = GuestMemory::realize(
            &vm,
            map.clone(),
            GpaLedger::default(),
            &initial,
            &Backing::AnonymousPrivate,
        )
        .unwrap();
        let old_slots = memory.slots.clone();
        let old_view = memory.view.memory().into_inner();
        // An independently registered overlapping GPA forces the real KVM ioctl to fail.
        let external = back(&region(99, MIB, PAGE_SIZE), &Backing::AnonymousPrivate)
            .unwrap()
            .register(&vm, SlotId(10))
            .unwrap_or_else(|f| panic!("{}", f.error));
        assert!(
            memory
                .commit(
                    &vm,
                    LayoutChange::Add(region(1, MIB, PAGE_SIZE)),
                    &Backing::AnonymousPrivate
                )
                .is_err()
        );
        assert_eq!(memory.layout, initial);
        assert_eq!(memory.slots, old_slots);
        assert!(Arc::ptr_eq(&old_view, &memory.view.memory().into_inner()));
        drop(external);
        memory
            .commit(
                &vm,
                LayoutChange::Add(region(1, MIB, PAGE_SIZE)),
                &Backing::AnonymousPrivate,
            )
            .unwrap();
        let old = memory.view.memory();
        let weak = Arc::downgrade(&memory.realized[&RegionId(1)].backed.mapping);
        memory
            .commit(
                &vm,
                LayoutChange::Remove(RegionId(1)),
                &Backing::AnonymousPrivate,
            )
            .unwrap();
        assert_eq!(memory.view.memory().num_regions(), 1);
        old.write_slice(&[77], GuestAddress(MIB)).unwrap();
        assert_eq!(old.read_obj::<u8>(GuestAddress(MIB)).unwrap(), 77);
        drop(old);
        assert!(weak.upgrade().is_none());
        assert_eq!(memory.slots, old_slots);
        memory
            .commit(
                &vm,
                LayoutChange::Remove(RegionId(0)),
                &Backing::AnonymousPrivate,
            )
            .unwrap();
        assert_eq!(memory.view.memory().num_regions(), 0);
        memory
            .commit(
                &vm,
                LayoutChange::Add(region(5, 0, PAGE_SIZE)),
                &Backing::AnonymousPrivate,
            )
            .unwrap();
        drop(old_view);
        let weak = Arc::downgrade(&memory.realized[&RegionId(5)].backed.mapping);
        drop(memory);
        assert!(weak.upgrade().is_none());
        // Teardown really removed the slot, rather than merely retaining its mapping.
        drop(
            back(&region(6, 0, PAGE_SIZE), &Backing::AnonymousPrivate)
                .unwrap()
                .register(&vm, SlotId(0))
                .unwrap_or_else(|f| panic!("{}", f.error)),
        );
    }

    #[test]
    fn kvm_remove_and_unregister_failure_leave_ownership_unchanged() {
        let Some(kvm) = kvm() else {
            return;
        };
        let vm = kvm.create_vm().unwrap();
        let map = map(1, 36);
        let initial =
            MemoryLayout::replay(&map, &[LayoutChange::Add(region(0, 0, PAGE_SIZE))]).unwrap();
        let mut memory = GuestMemory::realize(
            &vm,
            map,
            GpaLedger::default(),
            &initial,
            &Backing::AnonymousPrivate,
        )
        .unwrap();
        let old_view = memory.view.memory().into_inner();
        let old_slots = memory.slots.clone();
        // Substitute a harmless non-KVM descriptor only inside the test to
        // inject a deterministic deletion error without closing any live fd.
        let original_vm = memory
            .realized
            .get_mut(&RegionId(0))
            .unwrap()
            .vm
            .replace(Arc::new(std::fs::File::open("/dev/null").unwrap().into()))
            .unwrap();
        assert!(
            memory
                .commit(
                    &vm,
                    LayoutChange::Remove(RegionId(0)),
                    &Backing::AnonymousPrivate
                )
                .is_err()
        );
        assert_eq!(memory.layout, initial);
        assert_eq!(memory.slots, old_slots);
        assert!(Arc::ptr_eq(&old_view, &memory.view.memory().into_inner()));
        memory.realized.get_mut(&RegionId(0)).unwrap().vm = Some(original_vm);
        // Slot exhaustion is also a failed transaction, before any mapping or ioctl.
        let original_slots = std::mem::replace(&mut memory.slots, SlotIds::new(0));
        assert!(
            memory
                .commit(
                    &vm,
                    LayoutChange::Add(region(1, PAGE_SIZE, PAGE_SIZE)),
                    &Backing::AnonymousPrivate
                )
                .is_err()
        );
        assert_eq!(memory.layout, initial);
        assert!(Arc::ptr_eq(&old_view, &memory.view.memory().into_inner()));
        memory.slots = original_slots;
        memory
            .commit(
                &vm,
                LayoutChange::Remove(RegionId(0)),
                &Backing::AnonymousPrivate,
            )
            .unwrap();

        let mut registered = back(&region(2, 0, PAGE_SIZE), &Backing::AnonymousPrivate)
            .unwrap()
            .register(&vm, SlotId(0))
            .unwrap_or_else(|f| panic!("{}", f.error));
        let mapping = Arc::clone(&registered.backed.mapping);
        let original_vm = registered
            .vm
            .replace(Arc::new(std::fs::File::open("/dev/null").unwrap().into()))
            .unwrap();
        let mut failed = match registered.unregister(&vm) {
            Err(failed) => failed,
            Ok(_) => panic!("injected deletion unexpectedly succeeded"),
        };
        assert!(Arc::ptr_eq(&mapping, &failed.unchanged.backed.mapping));
        assert_eq!(failed.unchanged.slot(), SlotId(0));
        failed.unchanged.vm = Some(original_vm);
        drop(failed);
        drop(mapping);
        let backed = back(&region(3, 0, PAGE_SIZE), &Backing::AnonymousPrivate).unwrap();
        let mapping = Arc::clone(&backed.mapping);
        let failed = match backed.register(&vm, SlotId(kvm.get_nr_memslots() as u32)) {
            Err(failed) => failed,
            Ok(_) => panic!("out-of-range slot unexpectedly succeeded"),
        };
        assert_eq!(failed.unchanged.region(), RegionId(3));
        assert!(Arc::ptr_eq(&mapping, failed.unchanged.mapping()));
    }

    #[test]
    fn kvm_failed_realization_removes_earlier_slots() {
        let Some(kvm) = kvm() else {
            return;
        };
        let vm = kvm.create_vm().unwrap();
        let map = map(4, 36);
        let target = MemoryLayout::replay(
            &map,
            &[
                LayoutChange::Add(region(0, 0, PAGE_SIZE)),
                LayoutChange::Add(region(1, MIB, PAGE_SIZE)),
            ],
        )
        .unwrap();
        let external = back(&region(99, MIB, PAGE_SIZE), &Backing::AnonymousPrivate)
            .unwrap()
            .register(&vm, SlotId(10))
            .unwrap_or_else(|f| panic!("{}", f.error));
        assert!(
            GuestMemory::realize(
                &vm,
                map,
                GpaLedger::default(),
                &target,
                &Backing::AnonymousPrivate
            )
            .is_err()
        );
        drop(external);
        drop(
            back(&region(0, 0, PAGE_SIZE), &Backing::AnonymousPrivate)
                .unwrap()
                .register(&vm, SlotId(0))
                .unwrap_or_else(|f| panic!("{}", f.error)),
        );
    }
}

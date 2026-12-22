//! Guest memory for tests.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use memory::{
    BackingKind, BackingSpec, DirtyBitmap, HostMemory, LeaseTable, MemoryAccess, MemoryMap,
    QsbrDomain, RegionKind, RegionRecord, ViewCell, ViewSnapshot, host_page_size,
};
use primitive::{BackingId, GpaRange, RegionId};

/// 16 pages of RAM at address 0.
pub(crate) struct GuestRam {
    pub cell: Arc<ViewCell>,
    pub domain: Arc<QsbrDomain>,
    pub dirty: Arc<DirtyBitmap>,
    _host: HostMemory,
}

impl GuestRam {
    pub(crate) fn new() -> Self {
        let page = host_page_size();
        let range = GpaRange::from_start_len(0.into(), 16 * page.get()).unwrap();
        let (backing, region) = (BackingId::new(0), RegionId::new(0));
        let spec = BackingSpec {
            size: range.len(),
            page_size: page,
            kind: BackingKind::SealedMemfd,
        };
        let record = RegionRecord {
            id: region,
            kind: RegionKind::Ram,
            backing,
            backing_offset: 0,
            access: MemoryAccess::ReadWrite,
        };
        let map = MemoryMap::new().add_backing(backing, spec).unwrap();
        let map = map.add_region(range, record).unwrap();
        let mut host = HostMemory::new(range.len()).unwrap();
        host.realize(&map).unwrap();
        let dirty = Arc::new(DirtyBitmap::new(range.len(), page));
        let snapshot = ViewSnapshot::build(
            0,
            &map,
            &host,
            &[],
            &BTreeSet::new(),
            &mut LeaseTable::new(),
            &BTreeMap::from([(region, Arc::clone(&dirty))]),
        );
        Self {
            cell: Arc::new(ViewCell::new(Box::new(snapshot.unwrap()))),
            domain: Arc::new(QsbrDomain::new(1)),
            dirty,
            _host: host,
        }
    }
}

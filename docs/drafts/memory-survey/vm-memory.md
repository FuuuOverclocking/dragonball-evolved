# rust-vmm (vm-memory 0.18 / linux-loader 0.14 / virtio-queue 0.18) 内存设施调研

> 状态: M0 原始调研报告, 由研究子代理生成, 引用未全部人工核对.

## 概览
- 源码根目录: `/root/.cargo/registry/src/index.crates.io-1949cf8c6b5b557f` (下文引用均相对于此目录).
- 定位: `vm-memory` 只定义消费者侧访问接口, 不定义内存管理(创建/热插拔/事务)协议 (`vm-memory-0.18.0/DESIGN.md:11-17`, `vm-memory-0.18.0/TODO.md:3`).
- 核心 trait 分层 (0.18 重构后): `GuestAddressSpace` (获取快照句柄) -> `GuestMemory` (新增, 带 `Permissions` 与 IOMMU 翻译能力的虚拟/物理统一入口) -> blanket impl `Bytes<GuestAddress>` (`vm-memory-0.18.0/src/guest_memory.rs:230-241,591-740,815-899`); 底层物理集合为 `GuestMemoryBackend` -> `GuestMemoryRegion` -> `VolatileMemory` / `VolatileSlice` (`vm-memory-0.18.0/src/region.rs:41-170`, `vm-memory-0.18.0/src/volatile_memory.rs:101-301,396-401`).
- 所有权链: `GuestMemoryAtomic<M>` 持有 `Arc<(ArcSwap<M>, Mutex<()>)>` (`vm-memory-0.18.0/src/atomic.rs:28-35`); `GuestMemoryMmap<B>` 即 `GuestRegionCollection<GuestRegionMmap<B>>`, 持有 `Vec<Arc<GuestRegionMmap<B>>>` (`vm-memory-0.18.0/src/region.rs:191-193`, `vm-memory-0.18.0/src/mmap/mod.rs:188`); `GuestRegionMmap<B>` 持有 `Arc<MmapRegion<B>>` (`vm-memory-0.18.0/src/mmap/mod.rs:57-60`); `MmapRegion<B>` 持有裸指针、`Option<FileOffset>` (`Arc<File>`)、位图 `B` 与 `owned: bool` (`vm-memory-0.18.0/src/mmap/unix.rs:215-224`, `vm-memory-0.18.0/src/guest_memory.rs:138-141`).
- 写入数据流: 消费者 (`linux-loader` / `virtio-queue`) 经 `Bytes` 或 `GuestMemory::get_slices(..., Permissions)` 获得 `VolatileSlice<'a, BS>` -> 经 `PtrGuard`/`PtrGuardMut` 访问宿主内存并触发 `BitmapSlice::mark_dirty` (`vm-memory-0.18.0/src/guest_memory.rs:594-739`, `vm-memory-0.18.0/src/volatile_memory.rs:708-854`, `vm-memory-0.18.0/src/io.rs:227-355`).
- 消费者依赖面分裂: `linux-loader 0.14` 绑定 `GuestMemoryBackend`, `virtio-queue 0.18` 仅绑定新 `GuestMemory` (`linux-loader-0.14.0/src/loader/mod.rs:176-184`, `virtio-queue-0.18.0/src/lib.rs:148-281`).

## Q4 访问模型
- 做法:
  - **两层 trait 分离 (`GuestMemoryBackend` vs `GuestMemory`)**:
    - 0.18 将旧 `GuestMemory` 更名为 `GuestMemoryBackend`, 表示*不可变*的物理 `GuestMemoryRegion` 集合, 禁止内部可变性以保证视图一致 (`vm-memory-0.18.0/src/guest_memory.rs:270-293`). 其唯一必需方法是 `iter(&self) -> impl Iterator<Item = &Self::R>`, 其余 (`num_regions`、`find_region` 线性扫描、`last_addr`、`to_region_addr`、`check_range`、`checked_offset`、`get_host_address`、`get_slice`、`get_slices`) 均有默认实现 (`vm-memory-0.18.0/src/guest_memory.rs:284-494`).
    - 新 `GuestMemory` (PR #327 原名 `IoMemory`, PR #362 更名) 面向可能经 IOMMU 碎片化且动态变化的地址空间, 仅包含 3 个方法: `check_range(addr, count, access: Permissions)`、`get_slices(addr, count, access: Permissions) -> Result<impl GuestMemorySliceIterator>` 与 `physical_memory() -> Option<&Self::PhysicalMemory>` (`vm-memory-0.18.0/src/guest_memory.rs:803-849`).
    - `Permissions` 为 2-bit 枚举 (`No = 0b00`, `Read = 0b01`, `Write = 0b10`, `ReadWrite = 0b11`), 支持 `allow()`、`has_write()` 及位运算 (`vm-memory-0.18.0/src/guest_memory.rs:743-801`).
    - 所有 `GuestMemoryBackend` 通过 blanket impl 自动实现 `GuestMemory` (恒等映射, 直接丢弃 `_access` 权限参数, `physical_memory()` 返回 `Some(self)`), 而所有 `GuestMemory` 通过 blanket impl 自动实现 `Bytes<GuestAddress>` (`vm-memory-0.18.0/src/guest_memory.rs:591-740,879-899`).
  - **为何不能用 `&[u8]` / `&mut [u8]` 与 `VolatileSlice` 语义**:
    - guest vCPU 与 DMA 并发改写客户机内存, 若构造 Rust 引用/切片会违反别名规则与无数据竞争前提, 导致 UB (`vm-memory-0.18.0/src/volatile_memory.rs:11-27`, `vm-memory-0.18.0/CHANGELOG.md:188-193`).
    - 因此 0.11 废弃并于 0.17 移除 `as_slice`/`as_slice_mut` 与 `std::io::{Read, Write}` 路径, 改用 `VolatileSlice<'a, B>` (封装 `*mut u8`、`size`、`bitmap` 与 Xen 用的 `Option<&'a MmapInfo>`) 配合 `ReadVolatile`/`WriteVolatile` (`vm-memory-0.18.0/CHANGELOG.md:55-58,138-149`, `vm-memory-0.18.0/src/volatile_memory.rs:396-401`, `vm-memory-0.18.0/src/io.rs:35-125`).
    - 裸指针获取需经 `PtrGuard`/`PtrGuardMut` (0.12 为 Xen Grant 按需映射引入, 非 Xen Linux 下 `MmapInfo = PhantomData<()>`, 为零开销包装) (`vm-memory-0.18.0/src/volatile_memory.rs:45-46,322-392,452-460`).
    - `VolatileRef` 与 `VolatileArrayRef` 内部转为 `*mut Packed<T>` (`#[repr(C, packed)]`) 执行 `read_volatile`/`write_volatile`, 避免非对齐访问 UB; `ByteValued` 标记无 padding/无引用的 POD 类型 (`vm-memory-0.18.0/src/volatile_memory.rs:317-318,885-981`, `vm-memory-0.18.0/src/bytes.rs:24-35`).
    - 注意: `VolatileSlice::read`/`write` 经 `copy_slice` 实现, 仅在 `total <= size_of::<usize>()` (x86-64 下 <= 8 字节) 时调用按对齐拆分 8/4/2/1 字节的 `copy_slice_volatile`, 大于 8 字节则直接调用非 volatile 的 `std::ptr::copy_nonoverlapping` (`vm-memory-0.18.0/src/volatile_memory.rs:1336-1420`).
  - **原子访问支持**:
    - `AtomicInteger` 覆盖 `Atomic{I,U}{8,16,32,64,size}`, `AtomicAccess` 将对应整数绑定到原子类型 (`vm-memory-0.18.0/src/atomic_integer.rs:12-81`, `vm-memory-0.18.0/src/bytes.rs:180-224`).
    - `VolatileMemory::get_atomic_ref<T: AtomicInteger>` 校验越界与自然对齐 (`check_alignment`) 后强转为 `&T` (`vm-memory-0.18.0/src/volatile_memory.rs:263-280,679-689`).
    - `Bytes::load`/`store` 在 `GuestMemory` 上仅取 `get_slices(addr, size_of::<O>(), Read/Write)` 的首个切片调用 `VolatileSlice::load`/`store` (`vm-memory-0.18.0/src/guest_memory.rs:721-739`, `vm-memory-0.18.0/src/volatile_memory.rs:844-854`); 跨 region 或跨 IOMMU 碎片边界、未对齐均报错, 且 `Error::from(volatile_memory::Error)` 将 `OutOfBounds`/`Overflow`/`TooBig`/`Misaligned` 统一折叠为 `Error::InvalidBackendAddress` (`vm-memory-0.18.0/src/guest_memory.rs:96-113`).
    - `Bytes` 仅暴露 `load`/`store`, 不含 `fetch_add`/`compare_exchange` 等 RMW 原语 (`vm-memory-0.18.0/src/bytes.rs:414-419`).
  - **mmap 后端与文件后备**:
    - `GuestMemoryMmap<B>` 是 `GuestRegionCollection<GuestRegionMmap<B>>` 的类型别名, 按 `start_addr` 排序且严格不重叠, `find_region` 为二分查找 (`vm-memory-0.18.0/src/region.rs:191-263,310-318`, `vm-memory-0.18.0/src/mmap/mod.rs:188`).
    - `MmapRegionBuilder` 支持自定义 `prot`、`flags` (禁止 `MAP_FIXED`, 返 `Error::MapFixed`)、`file_offset` (`FileOffset` 含 `Arc<File>` 与 `start: u64`)、`hugetlbfs`、`bitmap` 以及外部已映射裸指针 `with_raw_mmap_pointer` / `build_raw` (要求页对齐, 设 `owned = false`) (`vm-memory-0.18.0/src/mmap/unix.rs:49-203,302-308`, `vm-memory-0.18.0/src/guest_memory.rs:138-168`).
    - `GuestRegionMmap::with_arc` 与 `get_mmap` 支持同一 `Arc<MmapRegion<B>>` 绑定到不同 `guest_base` (用于 GPA/HVA 视图切换或改基址而不重 mmap) (`vm-memory-0.18.0/src/mmap/mod.rs:79-97,751-756`).
  - **API 演进 (0.16 -> 0.17 -> 0.18)**:
    - 0.16: 移除 `GuestMemoryIterator` trait, 改用 RPITIT `impl Iterator`; 新增 `AtomicBitmap::enlarge` (`vm-memory-0.18.0/CHANGELOG.md:77-88`).
    - 0.17: 泛化 `GuestRegionCollection` (文档笔误称 `GuestRegionContainer`); 新增 `get_slices()`, 废弃 `try_access()`; `read_volatile_from`/`write_volatile_to` 移至 `Bytes`; `GuestAddressSpace: Clone`; `GuestMemoryRegion::bitmap()` 改返 `BitmapSlice`; 新增 `GuestMemoryRegionBytes`; 移除 `as_slice`/`as_ptr` 与 `check_file_offset` (`vm-memory-0.18.0/CHANGELOG.md:28-70`).
    - 0.18: 旧 `GuestMemory` -> `GuestMemoryBackend`, 新 `IoMemory` -> `GuestMemory`, 新增 `iommu` feature (`vm-memory-0.18.0/CHANGELOG.md:3-23`).
  - **消费者精确 trait 约束**:
    - **`linux-loader 0.14.0`** (依赖 `vm-memory = "0.18"`, `linux-loader-0.14.0/Cargo.toml:57-58`):
      - `KernelLoader::load<F, M: GuestMemoryBackend>` (`Elf::load` / `BzImage::load`): 约束 `M: GuestMemoryBackend`, `F: Read + ReadVolatile + Seek` (`linux-loader-0.14.0/src/loader/mod.rs:176-184`, `linux-loader-0.14.0/src/loader/elf/mod.rs:203-211`). 其中 `Elf::load` 实际仅调用 `guest_mem.read_exact_volatile_from` (`linux-loader-0.14.0/src/loader/elf/mod.rs:285-287`).
      - `load_cmdline<M: GuestMemoryBackend>`: 调用 `guest_mem.last_addr()` 与 `guest_mem.write_slice()` (`linux-loader-0.14.0/src/loader/mod.rs:222-250`).
      - `BootConfigurator::write_bootparams<M: GuestMemoryBackend>` (`PvhBootConfigurator`): 调用 `guest_memory.checked_offset()` 与 `guest_memory.write_slice()` (`linux-loader-0.14.0/src/configurator/mod.rs:124-126`, `linux-loader-0.14.0/src/configurator/x86_64/pvh.rs:146-181`).
      - 公共类型直接使用 `vm_memory::{GuestAddress, GuestUsize, ByteValued}`, 不依赖 `GuestAddressSpace`、`GuestMemoryMmap` 或 `Bitmap`.
    - **`virtio-queue 0.18.0`** (依赖 `vm-memory = "0.18.0"`, `virtio-queue-0.18.0/Cargo.toml:47-48`):
      - 生产代码**完全不依赖 `GuestMemoryBackend` 与 `GuestAddressSpace`**, 仅依赖新 `GuestMemory` 及 `Bytes`/`Permissions`/`VolatileSlice`/`BitmapSlice`/`WithBitmapSlice`/`GuestAddress`/`ByteValued`/`Le{16,32,64}`.
      - `QueueT` / `Queue` / `QueueSync`: `is_valid`、`used_idx`、`add_used`、`enable_notification`、`disable_notification`、`needs_notification` 约束 `M: GuestMemory` (`avail_idx` 为 `M: GuestMemory + ?Sized`), 实际调用 `check_range(..., Read/Write)`、`load`、`store`、`write_obj` (`virtio-queue-0.18.0/src/lib.rs:148-232`, `virtio-queue-0.18.0/src/queue.rs:210,221,268,316-330,423,435,463-475`).
      - `QueueT::pop_descriptor_chain` 与 `AvailIter::next` 约束 `M: Clone + Deref, M::Target: GuestMemory`; `QueueOwnedT::iter` 与 `DescriptorChain<M>` 约束 `M: Deref, M::Target: GuestMemory` (`virtio-queue-0.18.0/src/lib.rs:265-281`, `virtio-queue-0.18.0/src/queue.rs:679-758`, `virtio-queue-0.18.0/src/chain.rs:36-203`). `DescriptorChain::next` 调用 `self.mem.read_obj::<Descriptor>` (`virtio-queue-0.18.0/src/chain.rs:176`).
      - `Reader::new` / `Writer::new` (及 `DescriptorChain::reader`/`writer`): 约束 `M: GuestMemory`, `<M as GuestMemory>::Bitmap: WithBitmapSlice<'a, S = B>`, `T: Deref, T::Target: GuestMemory + Sized`; 调用 `mem.get_slices(addr, len, Permissions::Read/Write)` 一次性收集所有 `VolatileSlice<'a, B>` 到 `VecDeque`, 随后 `io::Read`/`io::Write` 直接用 `ptr_guard`/`ptr_guard_mut` + `copy_nonoverlapping`, `Writer::write` 手动调 `vs.bitmap().mark_dirty` (`virtio-queue-0.18.0/src/descriptor_utils.rs:158-249,266-346`, `virtio-queue-0.18.0/src/chain.rs:92-107`).
- 证据:
  - `vm-memory-0.18.0/src/guest_memory.rs:270-494,591-899`
  - `vm-memory-0.18.0/src/volatile_memory.rs:11-27,263-280,317-401,679-855,1336-1420`
  - `vm-memory-0.18.0/src/io.rs:35-125,227-355`
  - `vm-memory-0.18.0/src/mmap/mod.rs:57-97,188`, `vm-memory-0.18.0/src/mmap/unix.rs:49-203,302-308`
  - `vm-memory-0.18.0/CHANGELOG.md:3-88,138-193`
  - `linux-loader-0.14.0/src/loader/mod.rs:176-184,222-250`, `linux-loader-0.14.0/src/loader/elf/mod.rs:203-211,285-287`, `linux-loader-0.14.0/src/configurator/x86_64/pvh.rs:146-181`
  - `virtio-queue-0.18.0/src/lib.rs:148-281`, `virtio-queue-0.18.0/src/queue.rs:300-340,414-530,679-759`, `virtio-queue-0.18.0/src/chain.rs:36-203`, `virtio-queue-0.18.0/src/descriptor_utils.rs:158-346`
- 对我们的含义:
  - 推断: **可直接复用**: `vm-memory 0.18` 的基础访问 trait 与值类型 (`VolatileSlice`、`ReadVolatile`/`WriteVolatile`、`ByteValued`、`Bytes`、`Permissions`、`GuestAddress`、`Bitmap`/`BitmapSlice`) 稳定且被 `linux-loader`/`virtio-queue` 公共 API 硬编码, 应作为外部消费者兼容协议沿用.
  - 推断: **应包装/隔离, 不直接作核心数据结构**: `GuestMemoryMmap`、`GuestRegionCollection`、`MmapRegion` 不承载 slot ID、区域类别(RAM/ROM/BAR/virtio-mem)、DMA 固定计数、事务与序列化重放记录, 且 `vm-memory` 连续三个 0.x 版本均有破坏性重构; 应把 `vm-memory` 的 trait 实现收敛到自有 `memory` crate 的薄适配层 (`compat`), 避免其类型渗入纯决策层.
  - 推断: **自有内存模型需向消费者提供的最小契约**:
    1. 启动期物理视图实现 `GuestMemoryBackend` (本质只需 `GuestMemoryRegion::len`/`start_addr`/`bitmap`/`get_slice` + `GuestMemoryRegionBytes` + `iter`/`find_region`), 即可零修改接入 `linux-loader 0.14` (ELF/PVH/cmdline) 并在无 vIOMMU 时借 blanket impl 满足 `virtio-queue 0.18`.
    2. 运行期设备视图提供 `Clone + Deref<Target = V>` 的快照/守卫类型, 其中 `V: GuestMemory` (直通物理视图或经 vIOMMU 翻译视图均实现同一 `GuestMemory` trait), 即可同时满足 `virtio-queue 0.18` 的 `QueueT`、`AvailIter`、`DescriptorChain` 与 `Reader`/`Writer`.

## Q5 视图发布与回收 (并发协议)
- 做法:
  - **不可变快照 + `GuestAddressSpace` 抽象**: `GuestMemoryBackend` 禁止内部可变性; 可变内存图通过 `GuestAddressSpace::memory(&self) -> Self::T` (其中 `T: Clone + Deref<Target = M>`) 每次返回一个一致性快照 (`vm-memory-0.18.0/src/guest_memory.rs:230-241,270-275`). 静态场景下 `&M`/`Rc<M>`/`Arc<M>` 直接实现 `GuestAddressSpace` (`vm-memory-0.18.0/src/guest_memory.rs:243-268`).
  - **写时复制集合**: `GuestRegionCollection` 存 `Vec<Arc<R>>`, `insert_region`/`remove_region` 克隆外层 `Vec` 并返回新集合, 未变更的 region 通过 `Arc<R>` 与内层 `Arc<MmapRegion<B>>` 在新旧快照间共享 (`vm-memory-0.18.0/src/region.rs:191-193,269-300`, `vm-memory-0.18.0/src/mmap/mod.rs:58`).
  - **`GuestMemoryAtomic` + `arc-swap` 发布语义**:
    - 内部为 `Arc<(ArcSwap<M>, Mutex<()>)>` (`vm-memory-0.18.0/src/atomic.rs:28-35`). `Mutex<()>` 仅串行化写者 (`lock()` 返回 `GuestMemoryExclusiveGuard`), 读者调用 `memory()` 无锁执行 `ArcSwap::load()`, 返回 `GuestMemoryLoadGuard<M>` (`arc_swap::Guard<Arc<M>>`) (`vm-memory-0.18.0/src/atomic.rs:55-93,100-102`).
    - 写者调用 `guard.replace(new_map)` 执行 `ArcSwap::store(Arc::new(new_map))` (`vm-memory-0.18.0/src/atomic.rs:145-147`).
    - `arc-swap 1.9` 的 `store` -> `swap` 以 `SeqCst` 交换 `AtomicPtr`, 随后调用 `HybridStrategy::wait_for_readers` -> `Debt::pay_all`, 遍历各线程 debt 槽并将指向旧 `Arc<M>` 的活跃借用转换为 `Arc` 强引用计数加一, 之后释放 `ArcSwap` 自身持有的那份旧引用 (`arc-swap-1.9.3/src/lib.rs:480-496`, `arc-swap-1.9.3/src/strategy/hybrid.rs:199-206`, `arc-swap-1.9.3/src/debt/mod.rs:81-114`).
    - 结论: `replace()` **不会阻塞等待读者退出**, 只是把旧快照的生命周期转交给各读者持有的 `GuestMemoryLoadGuard` 或经 `into_inner()`/`Clone` 提升的 `Arc<M>` (`vm-memory-0.18.0/src/atomic.rs:110-121`).
  - **旧映射保活与 `Drop`/`munmap` 触发条件**:
    - 被移除的 `GuestRegionMmap` 受三重引用保活: (1) 所有未释放的旧 `GuestMemoryLoadGuard`/`Arc<M>` 中的 `GuestRegionCollection`; (2) `remove_region` 返回给调用者的 `Arc<R>` (`vm-memory-0.18.0/src/region.rs:290-295`); (3) 若通过 `get_mmap()`/`with_arc()` 共享了 `Arc<MmapRegion>`, 则还包括其他 `GuestRegionMmap` (`vm-memory-0.18.0/src/mmap/mod.rs:79-97`).
    - 直到最后一个 `Arc<MmapRegion<B>>` 被 drop 时, `MmapRegion::drop` 才检查 `self.owned`: 若为 `true` 则执行 `libc::munmap(self.addr, self.size)` (忽略返回值); 若由 `build_raw` 构造 (`owned = false`), 则**不执行 `munmap`** (`vm-memory-0.18.0/src/mmap/unix.rs:199,416-433`). `FileOffset` 的 `Arc<File>` 随 `MmapRegion` 一并释放 (`vm-memory-0.18.0/src/mmap/unix.rs:219`).
- 证据:
  - `vm-memory-0.18.0/src/guest_memory.rs:230-275,456-460`
  - `vm-memory-0.18.0/src/atomic.rs:28-148`
  - `vm-memory-0.18.0/src/region.rs:191-193,269-300`
  - `vm-memory-0.18.0/src/mmap/mod.rs:57-98`, `vm-memory-0.18.0/src/mmap/unix.rs:181-203,317-319,416-433`
  - `arc-swap-1.9.3/src/lib.rs:426-435,472-496`, `arc-swap-1.9.3/src/strategy/hybrid.rs:199-206`, `arc-swap-1.9.3/src/debt/mod.rs:81-114`
- 对我们的含义:
  - 推断: `GuestMemoryAtomic` 适合纯内存读者无锁读 (Q5 方案 b), 但对需要**确定性回收点**的 VMM 操作 (删除 KVM memslot、解除 VFIO DMA 映射、归还宿主内存/fd、live upgrade 移交) 存在结构性缺口:
    1. `replace()` 返回不代表旧读者已退出, 也没有 "等待全部旧 `Guard` 释放" 的同步原语; 若某设备 worker 把 `GuestMemoryLoadGuard` 或 `DescriptorChain<GuestMemoryLoadGuard>` 挂在阻塞 I/O 上, 旧 `MmapRegion` 无限期不 `munmap`.
    2. `get_host_address()` / `MmapRegion::as_ptr()` 产出的裸 HVA 脱离 Rust 借用与 `Arc` 计数; 传递给 KVM/VFIO/`io_uring` 后若误降 `Arc` 计数至 0, 会触发提前 `munmap` 破坏不变量 I3.
    3. 长期持有 `GuestMemoryLoadGuard` 会占用 `arc-swap` 线程局部有限的 fast debt 槽, 迫使同线程后续 `load()` 退化 (`arc-swap-1.9.3/src/lib.rs:428-434`).
  - 推断: 若我们最终选 Q5 方案 (d) (H1: 预留虚拟地址区间与 VM 同寿), 可完全不用 `MmapRegion` 的 `owned = true` 自动 `munmap` (要么自定义 `GuestMemoryRegion`, 要么用 `MmapRegion::build_raw` 设 `owned = false`), 而把布局视图的原子发布(仅决定 GPA 可见性)与宿主 VA 生命周期解耦, 显著简化 TLA+ 规约.

## Q8 DMA 映射与固定
- 做法:
  - **`vm-memory 0.18` 的 IOMMU 抽象 (仅在 `iommu` feature 启用, `vm-memory-0.18.0/Cargo.toml:51`)**:
    - `Iommu` trait (`vm-memory-0.18.0/src/iommu.rs:76-99`): 定义关联 GAT `type IotlbGuard<'a>: Deref<Target = Iotlb> + 'a` 与 `translate(&self, iova: GuestAddress, length: usize, access: Permissions) -> Result<IotlbIterator<Self::IotlbGuard<'_>>, Error>`. 设计契约是先查内部 `Iotlb`, 遇到 miss 或权限不足时由实现向外部数据源 (如 vhost-user front-end) 请求补充映射后重试 (`vm-memory-0.18.0/src/iommu.rs:10-13,71-75,90-92`).
    - `Iotlb` (`vm-memory-0.18.0/src/iommu.rs:131-326`): 使用 `rangemap::RangeMap<u64, IommuMapping>`, 不假定页大小, 支持任意字节粒度区间 (`vm-memory-0.18.0/src/iommu.rs:134-139`). `IommuMapping` 存 `target_source_diff: Wrapping<u64>` 与 `permissions: Permissions`, 以防止 `rangemap` 错误合并映射到同一物理基址的相邻 IOVA 区间 (`vm-memory-0.18.0/src/iommu.rs:105-121,217-227`).
    - `Iotlb::lookup` 先验证整个 `[iova, iova+length)` 无空洞 (`gaps`) 且每段均满足 `mapping.permissions().allow(access)`, 失败返回 `IotlbFails { misses, access_fails }`, 成功返回持有 `IotlbGuard` 的 `IotlbIterator` 逐段产出 `MappedRange { base, length }` (`vm-memory-0.18.0/src/iommu.rs:148-183,278-361`).
    - `IommuMemory<M: GuestMemoryBackend, I: Iommu>` (`vm-memory-0.18.0/src/iommu.rs:203-213,374-515`): 组合底层 `backend: M`、`iommu: Arc<I>`、`use_iommu: bool` 与独立 `bitmap: Arc<<M::R as GuestMemoryRegion>::B>`. 实现 `GuestMemory`: 关闭 IOMMU 时直通 `backend` (`physical_memory()` 返回 `Some(&backend)`); 开启时 `get_slices` 返回 `IommuMemorySliceIterator`, 持有 `IotlbIterator<I::IotlbGuard<'a>>`, 对每段 `MappedRange` 再调 `backend.get_slices`, 并替换切片位图为 `IommuMemory` 自身的 IOVA 位图 (`vm-memory-0.18.0/src/iommu.rs:477-618`).
    - `with_replaced_backend(&self, new_backend: M)` 允许在不重建 IOMMU 与位图的前提下替换底层物理内存 (`vm-memory-0.18.0/src/iommu.rs:395-402`).
  - **缺失部分 (明确核实未找到)**:
    - `vm-memory 0.18`、`linux-loader 0.14`、`virtio-queue 0.18` 中均**不存在** DMA 页面固定 (pinning)、VFIO/iommufd 集成、或 `RamDiscardManager` 式的丢弃/热拔协调接口; `GuestAddress` 仅被注释约定可兼作 GPA / IOVA / VUA (`vm-memory-0.18.0/DESIGN.md:138-141`), 未用不同类型区分地址空间.
- 证据:
  - `vm-memory-0.18.0/DESIGN.md:126-148`
  - `vm-memory-0.18.0/src/guest_memory.rs:803-899`
  - `vm-memory-0.18.0/src/iommu.rs:8-14,76-213,242-361,374-436,477-649`
  - `virtio-queue-0.18.0/src/descriptor_utils.rs:176-181,284-289`
- 对我们的含义:
  - 推断: `vm-memory 0.18` 的 `GuestMemory` trait (`Permissions` + `get_slices`) **非常适合**作为我们模拟设备 (virtio-pci + `virtio-queue`) 的统一 DMA 访问出口: 无 vIOMMU 时直通物理视图, 启用 virtio-iommu 时在设备侧套一层自定义 `IommuView: GuestMemory` (内部查客体驱动的独立 IOVA->GPA 映射表并做权限检查, 再落到物理视图), `virtio-queue` 无需感知模式切换.
  - 推断: **不应直接采用 `IommuMemory` 结构体**:
    1. 它为 vhost-user 定制, 开启 IOMMU 时把脏页写进按 `iova` 索引的独立位图 (`vm-memory-0.18.0/src/iommu.rs:191-202,599-602`), 既无法处理稀疏 64 位 IOVA 空间, 也会丢失物理 GPA/RAM 侧的脏页记录 (破坏 precopy 所需并集).
    2. `IotlbIterator` 在迭代期间持有 `IotlbGuard` (如 `RwLockReadGuard`), 而在 `virtio-queue` `Reader`/`Writer` 中 `get_slices` 收集完 `VolatileSlice` 后 `IotlbGuard` 即释放 (`virtio-queue-0.18.0/src/descriptor_utils.rs:176-182,284-290`), 后续 guest 发起 IOTLB invalidate 无法撤销已在途的 `VolatileSlice` (在 `virtio-iommu` 协议中需由我们的并发协议或设备 DMA quiesce 保证 IOVA unmap 响应前在途 DMA 结束).
    3. VFIO/iommufd 的 DMA 映射、页面固定计数与 balloon/virtio-mem 互斥 (I7) 必须完全由我们自有内存模型与外壳层实现, `vm-memory` 不提供任何支撑.

## Q9 脏页跟踪 (仅用户态脏页标记)
- 做法:
  - **抽象与零开销开关**: `Bitmap` trait (经 HRTB `for<'a> WithBitmapSlice<'a>` 避免生命周期参数) 定义 `mark_dirty(offset, len)`、`dirty_at(offset)`、`slice_at(offset)` (`vm-memory-0.18.0/src/bitmap/mod.rs:20-55`). `()` 为零开销空实现; `Option<B>` 提供可空包装 (`vm-memory-0.18.0/src/bitmap/mod.rs:59-109`). `BaseSlice<B>` (`RefSlice<'a, B>` / `ArcSlice<B>`) 记录 `base_offset`, 通过 `wrapping_add` 把子切片偏移平移回底层位图 (`vm-memory-0.18.0/src/bitmap/backend/slice.rs:14-95`).
  - **`AtomicBitmap` 实现与粒度**:
    - 底层为 `Vec<AtomicU64>`, 按可配置的 `page_size: NonZeroUsize` 对齐, 1 bit/页 (`NewBitmap::with_len` 读取 `sysconf(_SC_PAGE_SIZE)`, `Default` 为 `0x1000`) (`vm-memory-0.18.0/src/bitmap/backend/atomic_bitmap.rs:15-37,184-215`).
    - `set_addr_range(start_addr, len)` 计算 `[start_addr / page_size ..= start_addr.saturating_add(len - 1) / page_size]`, 越界位静默忽略, **逐 bit** 执行 `AtomicU64::fetch_or(1 << (n & 63), Ordering::SeqCst)` (`vm-memory-0.18.0/src/bitmap/backend/atomic_bitmap.rs:66-96`).
    - `get_and_reset()` 逐 word 执行 `fetch_and(0, Ordering::SeqCst)` 返回 `Vec<u64>` 快照并清零; `reset()` 逐 word 执行 `store(0, Ordering::Release)` (`vm-memory-0.18.0/src/bitmap/backend/atomic_bitmap.rs:134-146`).
    - `enlarge(&mut self, additional_size)` 需 `&mut self`, 无法在已共享的 `Arc<MmapRegion<AtomicBitmap>>` 上直接扩容 (`vm-memory-0.18.0/src/bitmap/backend/atomic_bitmap.rs:41-46`).
  - **写入自动标脏路径**:
    - `Bytes::write` / `write_slice` / `write_obj` -> `VolatileSlice::write` -> `<&[u8] as ReadVolatile>::read_volatile` -> `copy_to_volatile_slice` -> 写入完成后调 `slice.bitmap.mark_dirty(0, count)` (`vm-memory-0.18.0/src/guest_memory.rs:594-632`, `vm-memory-0.18.0/src/volatile_memory.rs:708-721,1441-1452`, `vm-memory-0.18.0/src/io.rs:318-339`).
    - `Bytes::read_volatile_from` -> `read_volatile_raw_fd` 执行 `libc::read`: 成功则 `mark_dirty(0, bytes_read)`, 失败 (`< 0`) 则**保守标记整个切片 `mark_dirty(0, buf.len())`** 以防部分写入漏记 (`vm-memory-0.18.0/src/io.rs:227-251`).
    - `Bytes::store` -> `VolatileSlice::store` 在 `r.store(...)` 后调 `mark_dirty(addr, size_of::<T>())`; `VolatileRef::store` 与 `VolatileArrayRef::copy_from`、`copy_to_volatile_slice` 亦在写入后调 `mark_dirty` (`vm-memory-0.18.0/src/volatile_memory.rs:624,844-849,963-969,1253,1308`).
    - `virtio-queue` 的 `Writer::write` 绕过 `VolatileSlice::write` 直接用 `ptr_guard_mut` + `copy_nonoverlapping`, 但显式补调 `vs.bitmap().mark_dirty(0, copy_len)` (`virtio-queue-0.18.0/src/descriptor_utils.rs:338-340`).
  - **不会自动标脏的逃生口**:
    - `MmapRegion::as_ptr()`、`GuestMemoryBackend::get_host_address()`、`PtrGuardMut::as_ptr()`、`VolatileMemory::aligned_as_mut()`、`VolatileMemory::get_atomic_ref()` 均明确注明不自动记录脏页, 需调用者自行经 `region.bitmap()` 或 `slice.bitmap()` 标记 (`vm-memory-0.18.0/src/guest_memory.rs:39-42`, `vm-memory-0.18.0/src/mmap/unix.rs:312-319`, `vm-memory-0.18.0/src/volatile_memory.rs:218-220,255-257,381-386`).
    - 0.17 起 `GuestMemoryRegion::bitmap()` 仅返回 `BitmapSlice` (无法调 `get_and_reset()`), 读取完整位图必须持有具体区域类型 (如 `MmapRegion::bitmap()`) (`vm-memory-0.18.0/CHANGELOG.md:50-51`, `vm-memory-0.18.0/src/mmap/unix.rs:382-384`).
- 证据:
  - `vm-memory-0.18.0/src/bitmap/mod.rs:20-109`
  - `vm-memory-0.18.0/src/bitmap/backend/atomic_bitmap.rs:15-146,184-215`
  - `vm-memory-0.18.0/src/bitmap/backend/slice.rs:14-95`
  - `vm-memory-0.18.0/src/volatile_memory.rs:218-220,255-257,381-386,621-625,844-849,963-969,1441-1452`
  - `vm-memory-0.18.0/src/io.rs:227-251,318-339`
  - `vm-memory-0.18.0/src/iommu.rs:191-202,599-602`
  - `virtio-queue-0.18.0/src/descriptor_utils.rs:338-340`
- 对我们的含义:
  - 推断: **先写内存、后 `SeqCst` 标脏**的顺序对 precopy 多轮收敛有利: 若一笔用户在途写入在 `get_and_reset()` 之前写入 RAM 但在其之后标脏, 该页仍会在下一轮被重传 (仅产生假阳性, 不漏脏); 但若在 `stop-and-copy` 停机后才收割位图, 必须确保所有用户态设备 worker 已 quiesce/drain 完成, 否则在途写入的延迟 `mark_dirty` 或未完成写可能破坏 I5.
  - 推断: **开关边界问题**: `vm-memory` 没有为 `AtomicBitmap` 提供运行期开关 (若用 `Option<AtomicBitmap>` 且仅在 region 创建时决定, 开启跟踪需重建 region/替换快照; 期间持有旧 `GuestMemoryLoadGuard` 或旧 `VolatileSlice` 的在途写入仍指向无位图或旧位图, 可能漏记!). 因此在我们的设计中, 自定义 `Bitmap` 实现可内置 `Arc<DirtyTracker>` (内部带原子使能开关 + 按 word 合并掩码的批量 `fetch_or`, 避免 `AtomicBitmap` 逐 bit `SeqCst` 开销), 开启跟踪时先置位使能标志再经一次全量/同步屏障确保所有在途写可见, 即可直接兼容 `VolatileSlice` 与 `virtio-queue` `Writer`.
  - 推断: 启用 vIOMMU 时, 我们的自定义 `IommuView::get_slices` 应保留底层物理 region 的 `BitmapSlice` (按 GPA/物理页标脏), 绝不效仿 `IommuMemory` 替换为 IOVA 位图, 从而保证用户态写、KVM dirty log 与 vhost-user log 在物理页空间自然求并集.

## 已知缺陷与痛点
- **非 volatile 拷贝与模块安全契约矛盾**: `volatile_memory.rs` 文档声称所有访问必须 volatile 以避免并发 UB (`vm-memory-0.18.0/src/volatile_memory.rs:20-27`), 但 `copy_slice` 仅对 `<= 8` 字节使用 `copy_slice_volatile`, 超过 8 字节 (含 `virtio-queue` 16 字节 `Descriptor` 的 `read_obj`) 退回非 volatile 的 `std::ptr::copy_nonoverlapping` (`vm-memory-0.18.0/src/volatile_memory.rs:1402-1420`); `VolatileSlice::copy_to_volatile_slice` 与 `VolatileArrayRef::copy_to_volatile_slice` 使用非 volatile `std::ptr::copy` 并留有 `FIXME` 注释且未调用 `ptr_guard` (`vm-memory-0.18.0/src/volatile_memory.rs:616-626,1245-1255`); `virtio-queue` 的 `Reader::read`/`Writer::write` 同样直接调 `copy_nonoverlapping` (`virtio-queue-0.18.0/src/descriptor_utils.rs:242,338`).
- **`Iotlb` 缺少溢出检查、容量淘汰与查询冗余**: `set_mapping`、`invalidate_mapping`、`lookup` 直接计算 `iova.0 + length as u64` 无溢出检查 (`vm-memory-0.18.0/src/iommu.rs:257,264,284`); 无 LRU 淘汰 (`Soft TODO`, `vm-memory-0.18.0/src/iommu.rs:249-254`), 恶意 guest 若大量映射且不主动 invalidate 可耗尽内存; `lookup` 失败时对同一范围最多遍历 `RangeMap` 4 次 (`vm-memory-0.18.0/src/iommu.rs:286-312`).
- **`IommuMemory` 位图模型强耦合 vhost-user**: 开启 IOMMU 时强制用 `self.iova.0 as usize` 索引单一大位图 (`vm-memory-0.18.0/src/iommu.rs:191-202,599-602`), 文档明确提示非 vhost-user 模型不要使用该类型.
- **`AtomicBitmap` 热点与不可动态扩充**: `set_addr_range` 即使在同一 `u64` word 内也逐 bit 做 `Ordering::SeqCst` 的 `fetch_or` (`vm-memory-0.18.0/src/bitmap/backend/atomic_bitmap.rs:85-95`); `enlarge(&mut self)` 无法在 `Arc<MmapRegion<AtomicBitmap>>` 上调用 (`vm-memory-0.18.0/src/bitmap/backend/atomic_bitmap.rs:41-46`).
- **`MmapRegion` 边界陷阱与文档错误**:
  - `MmapRegion::new` 文档写 "Creates a shared anonymous mapping", 实际传入 `MAP_PRIVATE` (`vm-memory-0.18.0/src/mmap/unix.rs:235-244`).
  - `MmapRegionBuilder::new_with_bitmap` 默认 `prot: 0` (`PROT_NONE`), 漏设会映射出不可读写区域 (`vm-memory-0.18.0/src/mmap/unix.rs:73-77`).
  - `GuestMemoryRegion::last_addr()` 执行 `self.len() - 1` 无 0 长度检查 (`vm-memory-0.18.0/src/region.rs:52-55`), 而 `MmapRegion::build_raw` 允许 `size == 0` (`vm-memory-0.18.0/src/mmap/unix.rs:181-202`).
  - `GuestRegionCollection::from_arc_regions` 拒绝空列表 (`NoMemoryRegion`), 但 `new()` 与 `remove_region` 可产生空集合 (`vm-memory-0.18.0/src/region.rs:213-215,245-247,293-295`).
  - `MmapRegion::drop` 忽略 `libc::munmap` 返回值 (`vm-memory-0.18.0/src/mmap/unix.rs:423`); `fds_overlap` 仅比较 raw fd 数值, 无法识别 `dup`/同 inode (`vm-memory-0.18.0/src/mmap/unix.rs:349-368`).
- **`GuestMemoryAtomic` 文档过时与无回收同步**: `into_inner` 注释仍写 "allows writers to proceed" (`vm-memory-0.18.0/src/atomic.rs:107-108`, 实际 `arc-swap 1.0+` 写者通过 `Debt::pay_all` 已无阻塞, `arc-swap-1.9.3/src/debt/mod.rs:81-114`), 且 `GuestMemoryAtomic` 未提供等待旧读者排空的 barrier.
- **错误诊断信息丢失**: `guest_memory::Error::from(volatile_memory::Error)` 把越界、溢出、过大、未对齐全部折叠成 `InvalidBackendAddress` (`vm-memory-0.18.0/src/guest_memory.rs:96-113`).
- **`GuestMemoryBackend` 与 `GuestMemory` 方法名冲突**: 两者均有 `check_range` 与 `get_slices` (签名不同), 同一作用域同时 import 会触发歧义 (`vm-memory-0.18.0/src/iommu.rs:1421-1422`).
- **跨版本破坏性变更频繁**: 0.16 -> 0.17 -> 0.18 每次均修改核心 trait (`vm-memory-0.18.0/CHANGELOG.md:3-88`), 导致 `virtio-queue` 等下游被迫连带发 major 版本 (`virtio-queue-0.18.0/CHANGELOG.md:9-27,79-83`).

## 对假设 H1-H5 的证据
- **H1** (预留 VA 与 VM 同寿, 不 `munmap`, 消除悬挂访问 I3): **不足以判断** (侧面支持其动机与兼容性). `GuestMemoryAtomic` + `MmapRegion::drop` 暴露了动态 `munmap` 的非确定性回收及裸指针逃逸风险 (`vm-memory-0.18.0/src/atomic.rs:145-147`, `vm-memory-0.18.0/src/mmap/unix.rs:317,416-433`, `arc-swap-1.9.3/src/lib.rs:480-496`), 且 `MmapRegion::build_raw` 已有 `owned = false` 机制证明 `vm-memory` 兼容外部长寿命映射 (`vm-memory-0.18.0/src/mmap/unix.rs:181-202,418`); 但 `madvise` 页面丢弃与 KVM memslot 行为不在本调研范围内.
- **H2** (不引入优先级叠加, 内存图构造时不重叠): **支持**. `GuestRegionCollection` 与 `GuestMemoryBackend` 原生假设物理区域排序且两两不重叠 (`MemoryRegionOverlap`, `vm-memory-0.18.0/src/region.rs:189,249-260`, `vm-memory-0.18.0/src/guest_memory.rs:289-292`), 无优先级叠加/FlatView 概念; BAR 解码规则不在本调研范围内.
- **H3** (采用 `vm-memory 0.18` 作为访问层, 自有模型负责布局、事务与记录): **支持** (推断需细化为"薄 trait 适配层"). `vm-memory` 明确只做消费者访问接口 (`vm-memory-0.18.0/DESIGN.md:11-17`, `vm-memory-0.18.0/TODO.md:3`), 且 `linux-loader 0.14` 与 `virtio-queue 0.18` 公共 API 直接绑定其 trait (`linux-loader-0.14.0/Cargo.toml:57-58`, `virtio-queue-0.18.0/Cargo.toml:47-48`); 但鉴于 0.16-0.18 的 API 剧烈变动及 `MmapRegion`/`IommuMemory`/`AtomicBitmap` 的局限, 应仅在适配层实现其 trait, 不把其具体类型引入决策层.
- **H4** (slot ID 与 GPA 分配作为记录重放): **无关**. `vm-memory`、`linux-loader`、`virtio-queue` 均不涉及 KVM memslot ID、资源分配账本或持久化重放 (`vm-memory-0.18.0/DESIGN.md:13-15,61-65`).
- **H5** (vIOMMU 映射表是 guest 驱动的独立状态, 不并入主内存图): **支持**. `vm-memory 0.18` 特意将不可变的物理 `GuestMemoryBackend` 与动态可变的 IOMMU 层 `GuestMemory` 解耦, `IommuMemory` 通过 `with_replaced_backend` 独立演化物理内存与 IOMMU 状态 (`vm-memory-0.18.0/src/guest_memory.rs:803-899`, `vm-memory-0.18.0/src/iommu.rs:203-213,395-402`), 且 `linux-loader` 仅看物理 `GuestMemoryBackend`, `virtio-queue` 仅看 `GuestMemory`.

## 问题清单之外的新发现
- **`virtio-queue 0.18` 的 Kani 形式化验证实践暴露了 `vm-memory` 的验证阻力**: `virtio-queue-0.18.0/src/queue/verification.rs:15-93,327-405` 专门手写了 `StubRegion` 与 `SingleRegionGuestMemory` 替代 `GuestMemoryMmap` 以运行 Kani 证明. 注释指出两大障碍: (1) `GuestMemoryMmap` 内部 `binary_search` 循环拖慢/需要 unwind; (2) `GuestMemoryBackend::check_range` 默认通过 `get_slices().all(...)` 迭代实现, Kani 无法证明其终止 (`virtio-queue-0.18.0/src/queue/verification.rs:327-333,355-367`). 推断: 我们面向形式化验证的纯决策层必须与 `vm-memory` 的通用默认迭代器解耦, 使用简单数据结构与显式有界控制流.
- **`linux-loader 0.14` 存在过强约束与边界 off-by-one 检查**:
  - `Elf::load` 要求 `M: GuestMemoryBackend`, 但函数体仅调用 `Bytes::read_exact_volatile_from` (`linux-loader-0.14.0/src/loader/elf/mod.rs:203-211,285-287`).
  - `PvhBootConfigurator::write_bootparams` (`linux-loader-0.14.0/src/configurator/x86_64/pvh.rs:159-168`) 与 `LinuxBootConfigurator::write_bootparams` (`linux-loader-0.14.0/src/configurator/x86_64/linux.rs:104-106`) 用 `checked_offset(addr, len)` 校验容量; 而 `GuestMemoryBackend::checked_offset` 校验的是 `addr + len` (末尾后一字节) 仍在内存内 (`vm-memory-0.18.0/src/guest_memory.rs:370-373`), 若启动参数恰好贴在区域尾端会误报 `PastRamEnd` (同 crate 的 `load_cmdline` 已在 v0.6.0 修正为 `len - 1`, `linux-loader-0.14.0/src/loader/mod.rs:236-243`, `linux-loader-0.14.0/CHANGELOG.md:123-125`).
- **`GuestMemory::write_volatile_to` 隐式转为 `write_all` 语义**: `vm-memory-0.18.0/src/guest_memory.rs:693-705` 为规避非 RAM 区域读副作用, 在 `write_volatile_to` 内部调用了 `slice.write_all_volatile_to`, 导致目标无法一次接收整段切片时直接失败而非返回已写字节数, 与 `VolatileSlice::write_volatile_to` (`vm-memory-0.18.0/src/volatile_memory.rs:827-835`) 语义不一致.
- **`vm-memory` 64 位编译门禁与无用传递依赖**: `vm-memory-0.18.0/src/lib.rs:23-25` 强制 64 位目标 (`compile_error!`, 契合我们 x86-64 目标); `virtio-queue-0.18.0/Cargo.toml:50-51` 声明了 `vmm-sys-util = "0.15.0"` 但在 `src/` 中未实际引用, `vm-memory-0.18.0` 仅在 `xen` feature 与测试中引用 `vmm-sys-util` (`vm-memory-0.18.0/Cargo.toml:53-57,87-98`).

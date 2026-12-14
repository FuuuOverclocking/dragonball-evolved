# 内存设施对照调研 (M0)

> 状态: M0 调研综合 (M0 后补充 crosvm Q5 专项调研, 见 `docs/drafts/memory-survey/crosvm.md`). 原始报告见 `docs/drafts/memory-survey/`. 研究计划见 `docs/drafts/memory-research.md`.

## 1. 总览

| 问题 | QEMU | Cloud Hypervisor | Firecracker | vm-memory 生态 | Linux 与规范约束 |
| :--- | :--- | :--- | :--- | :--- | :--- |
| Q1 事实来源与派生视图 | 双源 (`MemoryRegion` DAG + `RAMList`/`ram_addr_t`), listener 投影, vIOMMU 独立 | - (调研见 Q3/Q5/Q10: `MemoryManager` + 设备自持 BAR/pmem) | - (调研见 Q5/Q10: 启动冻结 `GuestMemoryMmap` + 独立设备区) | - (`GuestMemoryBackend` 物理视图与 `GuestMemory` 虚拟视图解耦) | - (KVM memslot 与 IOMMUFD IOAS 各自独立) |
| Q2 地址空间组合 | 优先级叠加 + `FlatView` 展平, 同级后写胜出; MSI-X 拆段或叠加 | 无优先级叠加, 分配器防重叠; BAR 冲突拒绝回滚; VFIO MSI-X 拆段 | 无叠加, `ResourceAllocator` 隔离窗口; BAR 逐个重定位, 不可互换 | 物理集合排序不重叠, 无优先级叠加 | PCIe 7.1 禁止 BAR 重叠、无冲突优先级, 窗口外 UR (读全 1 / 写忽略), MSI-X 4 KiB 隔离; KVM 拒重叠 (`-EEXIST`) |
| Q3 后备与所有权 | - (调研见 Q1/新发现: `RAMBlock` 持 fd/offset, CPR-transfer 优先 memfd) | 四分法 (复用 fd / 文件 / sealed memfd / 匿名), 一对多映射; vhost-user/热升级须 shared fd | 匿名 / 快照文件 / 单一 sealed `MemfdBacking`; `RawGuestRegionMmap` 独占 `munmap` | `MmapRegion` 持裸指针与 `FileOffset`, `owned` 开关控制 `Drop` `munmap` | `guest_memfd` 禁别名; IOMMUFD `MAP_FILE` 原生对接 memfd 移交 |
| Q4 访问模型 | - (调研见 Q5: RCU 读 `FlatView`, `MemoryRegionCache`, bounce buffer) | - (调研见 Q3/Q9: `vm-memory 0.18` + `AtomicBitmap` + 手动标脏) | 控制面 `vm-memory 0.18`, 热路径预解析 `GuestMemorySlice(Mut)` + 本地 `DirtyPages`, Clippy 禁 4 个 `ReadVolatile` 方法 | `GuestMemoryBackend` vs 新 `GuestMemory`(`Permissions`), `VolatileSlice` (>8B 非 volatile); `linux-loader` 绑前者, `virtio-queue` 绑后者 | - |
| Q5 发布与回收 | BQL 写 + RCU 读 `FlatView` + QOM owner 引用计数; 重叠删建 slot 触发 `accel_ioctl_inhibit` | `GuestMemoryAtomic`(`ArcSwap`), 生产代码从不 `remove_region`, RAM 永不 `munmap`; 通知失败 `exit(1)` | Guest RAM 采用方案 (d) 运行期零 `munmap` + `mprotect(PROT_NONE)`; pmem/VFIO 靠 KVM SRCU 后 `munmap` | `GuestMemoryAtomic` 写者无阻塞 (`Debt::pay_all`), 无等待旧读者排空屏障; 裸指针逃逸脱离 `Arc` | KVM 双缓冲 SRCU + `KVM_MEMSLOT_INVALID`; 模拟路径遇 invalid 退化为 MMIO; `DELETE+CREATE` 间隙有 MMIO exit |
| Q6 KVM memslot 策略 | 页内缩对齐; `virtio-mem` 可选 `dynamic-memslots` (`>=1 GiB`); 运行时搜空槽不持久化, 满时 `abort()` | 每 `GuestRegion` 1 slot, `virtio-mem` 单大 slot; 未查上限; 恢复时 slot ID 泄漏 | DRAM 1 slot/区, `virtio-mem` 均分 128 MiB/slot (`64*page` 对齐); 递增不回收, 恢复重算 | - | 仅 CREATE/DELETE/MOVE/FLAGS_ONLY, 无换后备原子替换; 上限 32764 (老核 509); 大页要求 GPA/HVA 低位一致; 默认 `SLOT_ZAP_ALL` |
| Q7 动态变化语义 | 覆盖全部 6 类; `virtio-mem` 有完整 plug 回滚, ACPI DIMM 热插无回滚; balloon 遇固定静默跳过 | ACPI 热插已弃用且无回滚; `virtio-mem` 先 discard 后 unmap 无回滚; balloon 未禁 VFIO | 无 ACPI 热插; `virtio-mem` 逐 slot 提交; balloon 合并 PFN + `discard_range`; VFIO 与三者硬互斥 | - | ACPI `_EJ0` 为唯一安全撤除点, `_OST` 不可依赖; `virtio-mem` / balloon 均可能永不收敛; `virtio-mem` 设备复位须保状态 |
| Q8 DMA 映射与固定 | 四计数器区分协同/非协同丢弃; 无 vIOMMU 经 `RamDiscardManager` 逐块 map; 有 vIOMMU 独立 `AddressSpace` (存在悬空 pin 漏洞) | 无 vIOMMU 跳过 `virtio-mem` 静态映射改 2 MiB 逐块 handler; 有 `virtio-iommu` 独立表 (不与 VFIO 迁移/快照共存) | 仅 Legacy VFIO Type1 全量恒等固定 DRAM; 硬禁止与 balloon/`virtio-mem`/pmem 共存; 无 vIOMMU/iommufd | `Iommu`/`Iotlb`/`IommuMemory` (仅 vhost-user 适用, IOVA 位图有缺陷); 无 pinning/VFIO 支持 | VFIO/IOMMUFD 长期 `FOLL_PIN` 且无 `mmu_notifier`, 禁止拆分 unmap; `madvise` 固定页静默分裂 CPU/DMA; IOMMUFD 拒 `VFIO_UPDATE_VADDR` 推 `MAP_FILE` + `CHANGE_PROCESS`; virtio-iommu 禁拆分 unmap |
| Q9 脏页跟踪 | 汇总至 `ram_list.dirty_memory`: KVM 位图(`MANUAL_PROTECT2`) / dirty ring + 用户写 + vhost + VFIO; 冻结分散且漏 BAR | 四源并集 (KVM + `AtomicBitmap` + vhost memfd + VFIO); `snapshot()` 后补一轮脏页; `VmOwnership` 冻结控制面 | KVM 位图 + `AtomicBitmap` + `commit_dirty`; 静态开关; 写盘失败写回位图; 曾插 VFIO/vhost 污染 diff 基线 | `AtomicBitmap` 逐 bit `SeqCst`, 无运行期开关; `ReadVolatile` 失败标脏全切片; 裸指针逃生口不标脏 | 位图 `MANUAL_PROTECT2` 须读前 `CLEAR_DIRTY_LOG`; x86 dirty ring 与位图互斥且须踢 vCPU 刷 PML; 删 slot 丢脏位 |
| Q10 快照、迁移与热升级 | - (调研见 Q1/Q9/新发现: 按 `RAMList` 导出, `virtio-mem` early_migration, CPR-transfer 传 memfd) | `config.json` + `state.json` + `memory-ranges`; 4 种恢复模式 (Copy/CoW/UFFD); `memfds` UDS 热升级 | `bitcode`+CRC64 状态 + 无头稀疏内存文件 (Full/Diff); UFFD / `SharedMemfd` UDS 移交 `[uffd, memfd]` | - | - (见 Q8: IOMMUFD `MAP_FILE` + `CHANGE_PROCESS` 适配 memfd 移交) |
| Q11 资源记录 | - (调研见 H4: GPA 迁移校验一致, slot ID 动态重算) | RAM GPA 与 PCI BDF/BAR 重放; 窗口/平台 MMIO/IRQ 重算; slot ID 泄漏 | - (调研见 Q6/Q10/H4: 4 地址分配器与 GPA 重放; slot ID 与 GSI 重算) | - | KVM UAPI 暴露 slot ID; `virtio-mem` 禁改布局; ACPI `_CRS` 固定 GPA; x86 须留 3 页 TSS |
| Q12 形式化切分 | 逻辑/生命周期耦合于可变图与 BQL/RCU, 难建模 | `VmOwnership` 体现类型隔离, 但回调与部分回滚耦合外壳 | 已用 Kani 证明 `DirtyPages`/`set_bits`/`iovec`, `validate_layout` 纯校验 | `virtio-queue` Kani 证明因循环/迭代器被迫绕开 `GuestMemoryMmap` | 协议边界与硬不变量清晰, 适合纯决策 + TLA+ 协议 + 薄外壳切分 |

## 2. 逐问题对照

### Q1 事实来源与派生视图
- **各实现做法**:
  - **QEMU**: 并存两套事实来源 — 拓扑来源为 `MemoryRegion` DAG (配 `RAMBlock.used_length` 与 `RamDiscardManager` populated 位图), 宿主后备与脏页来源为全局 `RAMList` (以独立 `ram_addr_t` 索引) (`qemu/include/system/ramlist.h:37-53`, `qemu/system/physmem.c:3109-3120`, 见 `memory-survey/qemu.md` Q1). `FlatView`、KVM memslot、VMM Worker 视图、vhost-user 视图及无 vIOMMU 的 VFIO 视图均由主图 (或主图与 populated 掩码的交集) 投影派生; 有 vIOMMU 时 VFIO 监听独立 `IOMMUMemoryRegion` (非主图投影); 迁移/快照按 `RAMList` 遍历再用 `RamDiscardManager` 过滤 (`qemu/hw/vfio/listener.c:524-620`, `qemu/migration/ram.c:963-980`).
  - **Cloud Hypervisor / Firecracker (交叉证据)**: 两者都将 RAM 事实集中在 VMM 内存管理对象 (`MemoryManager` / `KvmVm.guest_memory`), 而把 `virtio-pmem` 与 VFIO BAR 等设备后备内存放在设备自身独立持有、不进入 `GuestMemory` (`cloud-hypervisor/vmm/src/memory_manager.rs:456-495`, `cloud-hypervisor/virtio-devices/src/pmem.rs:268`; `firecracker/src/vmm/src/vstate/vm.rs:84`, `firecracker/src/vmm/src/vfio.rs:178`).
  - **vm-memory 0.18 (交叉证据)**: 将不可变物理视图 `GuestMemoryBackend` 与可能经 IOMMU 翻译的设备访问视图 `GuestMemory` 分离 (`vm-memory-0.18.0/src/guest_memory.rs:270-293,803-849`).
- **Linux / 规范约束**:
  - KVM memslot (`kvm->memslots[as_id]`) 与 VFIO/IOMMUFD (`vfio_dma` / `IOMMUFD_OBJ_IOAS`) 互不感知且生命周期独立 (`linux/virt/kvm/kvm_main.c:729-777`, `linux/Documentation/userspace-api/iommufd.rst:35-65`).
- **对我们的含义**:
  - 可将 "GPA 布局 (纯数据) + populated/属性记录" 与 "宿主后备 (`Backing`)" 分离, 避免 QEMU 的 `ram_addr_t` 隐式第二地址空间与 QOM 生命周期耦合 (见 `memory-survey/qemu.md` Q1).
  - KVM、VMM Worker、vhost-user 与无 vIOMMU VFIO 均可建模为主图 (加有效块掩码) 的纯投影; vIOMMU 映射表独立于主图; 快照/迁移内容按后备 + 有效块集导出.
- **尚存疑点**:
  - 宿主后备设备内存 (`virtio-pmem`, VFIO BAR, virtiofs DAX) 是否纳入统一内存图以便统一投影 KVM memslot 与检查不重叠, 还是像 Cloud Hypervisor/Firecracker 一样与 RAM `GuestMemory` 视图分流 (不进入 VFIO DMA/vhost-user)? 待决.

### Q2 地址空间组合
- **各实现做法**:
  - **QEMU**: 维护优先级树并展平为 `FlatView`; 同优先级按插入顺序 (`>=`) 后写胜出 (`qemu/system/memory.c:638-687,2506`). 核实 x86 叠加来源: PCI 空间 priority `-1` 叠在 RAM 下 (`qemu/hw/i386/pc.c:556-562`), PCI BAR 与桥窗口 priority `1` (`qemu/hw/pci/pci.c:1557-1558,1791-1792`), SMRAM/TSEG/SMBASE (`qemu/hw/pci-host/q35.c:412-426,579-683`), PAM 影子区 (`qemu/hw/pci-host/pam.c:33-70`), isa-bios/Option ROM/pflash (`qemu/hw/i386/x86-bios.c:20-31`, `qemu/hw/i386/pc_sysfw.c:61-65`), VFIO BAR 内 MSI-X 表 (无 `CAP_MSIX_MAPPABLE` 时拆成 0/1/2 段 mmap, 有时叠 `msix_table_mmio`, `qemu/hw/vfio/pci.c:1585-1662,1881-1886`), sub-page BAR 降优先级扩页 (`qemu/hw/vfio/pci.c:1364-1415`) 及硬件 quirks (`qemu/hw/vfio/pci-quirks.c:431-440`). 未映射 MMIO 读返回 `0` (`qemu/system/memory.c:1314-1341`).
  - **Cloud Hypervisor**: 无优先级叠加; RAM/保留洞与 PCI `_CRS` 窗口在构造时隔离, VFIO MSI-X 表与 NVIDIA quirk 通过 `carve_out_sparse_areas` 拆段映射 (`cloud-hypervisor/vmm/src/pci_segment.rs:67-87`, `cloud-hypervisor/pci/src/vfio.rs:2640-2738`). 对 guest BAR 重编程冲突采用分配器拒绝并回滚配置空间 ("先到先得"), 但 `AddressManager::move_bar` 存在部分回滚漏洞 (`cloud-hypervisor/vmm/src/device_manager.rs:843-858`).
  - **Firecracker**: 无优先级叠加; `ResourceAllocator` 静态隔离 DRAM/`mmio32`/`mmio64`/`past_mmio64`, VFIO BAR 按 MSI-X 表及 `sparse_mmap_cap` 拆段 mmap (`firecracker/src/vmm/src/vstate/resources.rs:43-91`, `firecracker/src/vmm/src/vfio.rs:857-1038`). BAR 逐个 `ExactMatch` 重定位, 不支持两 BAR 互换地址 (`firecracker/docs/device-passthrough.md:288`).
  - **vm-memory**: `GuestRegionCollection` 原生要求区域排序且严格不重叠 (`vm-memory-0.18.0/src/region.rs:189,249-260`).
- **Linux / 规范约束**:
  - PCIe Base 7.1 要求系统软件建立一致无重叠地址映射 (`7.5.1.2.1` `specs-pdf-to-txt/NCB-PCI_Express_Base_7.1.txt:66404-66406`, `6.23` `56150-56151`), TDISP 将 BAR 重叠列为必须拒绝的配置错误 (`11.3.8` `107032-107037`), 规范未规定冲突 BAR 优先级 (见 `memory-survey/linux-specs.md` Q2).
  - 桥窗口外或 Command MSE/IOSE=0 的访问终止为 Unsupported Request (`6.2.8.1` `48702-48703`, `7.5.1.1.3` `65825-65838`); 读 UR 无数据, 平台/RC 惯例合成全 1 (`2.3.2` `16836-16857`, `6.2.11` `48865-48895`); 写为 Posted Request, 静默丢弃 (`6.2.7` `48654-48659`).
  - PCIe 7.1 `7.7.2` 强制非 MSI-X CSR 不得与 MSI-X Table/PBA 共享自然对齐 4 KiB 页 (`71995-72001`), 直接支撑按 4 KiB 拆段 mmap.
  - KVM 同地址空间 memslot 重叠返回 `-EEXIST` (`linux/Documentation/virt/kvm/api.rst:1398`, `linux/virt/kvm/kvm_main.c:2128-2130`).
- **对我们的含义**:
  - 全部证据一致支持不引入优先级叠加: 宿主放置区域构造不重叠, guest BAR 用 "host bridge 窗口约束 + 对称冲突排除" 纯函数求解码集合 (同时规避 QEMU 的 BAR sizing `bit 63` 伪映射特判与 Cloud Hypervisor/Firecracker 逐个移动无法交换 BAR 的痛点), 未解码读返回全 1、写忽略; VFIO MSI-X 走拆段 mmap.
- **尚存疑点**:
  - `< 4 KiB` 的 sub-page VFIO BAR 处理策略 (全部保持陷入 MMIO 还是保证 guest BAR 分配占独占 4 KiB 页) 待决 (见 `memory-survey/qemu.md` Q2, `memory-survey/cloud-hypervisor.md` Q6).
  - x86-64 的 AMD HyperTransport 1012 GiB..1 TiB 保留洞及 KVM 3 页 TSS 保留区需纳入宿主固定布局约束 (见 `memory-survey/cloud-hypervisor.md` 新发现, `memory-survey/linux-specs.md` 新发现).

### Q3 后备与所有权
- **各实现做法**:
  - **Cloud Hypervisor**: `create_ram_region_raw` 四分法: (1) 热升级复用 fd (`MAP_SHARED`), (2) 常规文件 (`MAP_SHARED`/`MAP_PRIVATE`), (3) `shared || hugepages` 无文件时建 `memfd` 并 `F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_SEAL` (`hugepages` 强制 `MAP_SHARED` 避 VFIO pin 触发 CoW #4805), (4) 匿名 `MAP_PRIVATE` (`cloud-hypervisor/vmm/src/memory_manager.rs:2775-2815`). 跨越 MMIO/HT 空洞时用递增 `file_offset` 对同一文件一对多映射; `virtio-mem` 为单大后备按位图暴露; vhost-user/vfio-user/热升级均要求 `file_offset().is_some()` 且 shared (`cloud-hypervisor/vmm/src/config.rs:3433-3448`, `cloud-hypervisor/vmm/src/lib.rs:3456-3462`).
  - **Firecracker (交叉证据)**: 支持匿名、`File` 快照映射与单一 sealed `MemfdBacking` (内部偏移与快照文件一致, `firecracker/src/vmm/src/vstate/memory.rs:1040-1100`); `RawGuestRegionMmap` 独占 `munmap` 所有权, `vm_memory::GuestRegionMmap` 仅非拥有代理 (`owned = false`, `memory.rs:305-332,382`).
  - **QEMU (交叉证据)**: `RAMBlock` 统一持有 `host`/`fd`/`fd_offset`/`used_length`/`max_length`; QEMU 11 CPR-transfer 对 shared 匿名内存优先用 `memfd` 跨进程复用 (`qemu/system/physmem.c:2439-2530`).
  - **vm-memory (交叉证据)**: `MmapRegion` 持 `Option<FileOffset>` (`Arc<File>`) 与 `owned: bool`, `GuestRegionMmap::with_arc` 允许同一 `Arc<MmapRegion>` 绑定多 GPA (`vm-memory-0.18.0/src/mmap/mod.rs:79-97`, `unix.rs:215-224`).
- **Linux / 规范约束**:
  - `guest_memfd` 不可 resize, 且同一 `guest_memfd` 区间在 KVM 中不可被多个 memslot 重叠绑定 (禁止别名, `linux/Documentation/virt/kvm/api.rst:6372-6377,6503-6506`).
  - IOMMUFD `IOMMU_IOAS_MAP_FILE` + `IOMMU_IOAS_CHANGE_PROCESS` 原生以 memfd (+ offset) 建 DMA 映射并跨进程移交 (`linux/include/uapi/linux/iommufd.h:251-276,1197-1216`).
- **对我们的含义**:
  - 后备对象 (`Backing`: fd + offset + 映射属性 + `munmap` 所有权) 与 GPA 放置 (`Placement`) 分离是支持空洞分段、`virtio-mem` 与热升级的自然结构.
  - 默认或面向热升级/vhost-user/VFIO-cdev 场景使用 sealed `memfd` (`F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_SEAL`, `MAP_SHARED`) 具备跨子系统统一红利; 模型不依赖别名以兼容未来 `guest_memfd`.
- **尚存疑点**:
  - 普通非热升级 VM 是否也默认走 `memfd` (统一模型), 还是保留纯匿名 `MAP_PRIVATE | MAP_ANONYMOUS` 分支? 待决.

### Q4 访问模型
- **各实现做法**:
  - **vm-memory 0.18 生态**: 将旧 `GuestMemory` 更名为 `GuestMemoryBackend` (不可变物理集合), 新增面向 IOMMU 的 `GuestMemory` (`check_range`/`get_slices(..., Permissions)`/`physical_memory`) (`vm-memory-0.18.0/src/guest_memory.rs:270-293,803-899`). 用 `VolatileSlice` 避免对并发客体内存构造 `&[u8]` UB, 但 `copy_slice` 仅 `<= 8B` 走 volatile, `> 8B` 退回非 volatile `copy_nonoverlapping` (`vm-memory-0.18.0/src/volatile_memory.rs:1402-1420`); `Bytes` 仅含 `load`/`store` 无 RMW; `ReadVolatile` 失败时保守将全切片标脏 (`vm-memory-0.18.0/src/io.rs:227-251`). 消费者分裂: `linux-loader 0.14` 绑 `GuestMemoryBackend`, `virtio-queue 0.18` 仅绑新 `GuestMemory` (`linux-loader-0.14.0/src/loader/mod.rs:176-184`, `virtio-queue-0.18.0/src/lib.rs:148-281`).
  - **Firecracker**: 控制面经 `GuestRegionMmapExt` 实现 `vm-memory 0.18` `GuestMemoryRegion`; 热路径在队列初始化时预解析为不持引用的 `GuestMemorySlice(Mut)` (靠外部契约保活 VA) + 本地 `DirtyPages(AtomicU64)` + `Acquire`/`Release` fence + `Drop` 断言 `commit_dirty` (`firecracker/src/vmm/src/vstate/memory_slice.rs:30-296`, `queue.rs:244-262,526-594`); I/O 路径通过 `clippy.toml` 全仓封禁 `vm-memory` 4 个 `ReadVolatile`/`Bytes` 读方法, 改用无位图 `VolatileSlice` / `readv` / `io_uring` 完成后按实际字节手工标脏 (`firecracker/src/vmm/clippy.toml:9-20`, `sync_io.rs:108-144`, `async_io.rs:241-253`). 对未插 `virtio-mem` 槽位依赖 `mprotect(PROT_NONE)` 触发 SIGSEGV.
  - **Cloud Hypervisor (交叉证据)**: 经 `vm-memory 0.18` `Bytes` 写自动标脏, 绕过 `Bytes` 的 `readv`/异步块 I/O 手工调 `slice.bitmap().mark_dirty` (`cloud-hypervisor/net_util/src/queue_pair.rs:432-446`, `block/src/io/request.rs:544-561`).
- **Linux / 规范约束**: 无额外内核限制 (见上文 Rust 别名模型与 `vm-memory` 语义).
- **对我们的含义**:
  - 将 `vm-memory 0.18` 约束为自有 `memory` crate 外的薄兼容适配层: 启动物理视图实现 `GuestMemoryBackend` 满足 `linux-loader`, 设备运行视图实现 `GuestMemory` (含 vIOMMU 翻译与 `Permissions`) 满足 `virtio-queue`; 决策层不引入 `vm-memory` 类型 (也规避其 0.16-0.18 频繁破坏性变更与 Kani 验证障碍).
  - 不应盲信 `vm-memory` 的 `ReadVolatile` 自动标脏; 需设计防遗漏的显式标脏机制 (如 Firecracker 的 `clippy` 守卫或类型化写缓冲 + `Drop` 守卫), 且访问未插 `virtio-mem` 块应返回错误而非依赖 `PROT_NONE` SIGSEGV 杀 VMM (符合局部故障隔离).
- **尚存疑点**:
  - 是否需要在 `memory` 内为设备热路径提供类似 `GuestMemorySliceMut` 的预解析切片, 还是先统一经 `GuestMemory` / `VolatileSlice`? 若支持大块 `io_uring` / `preadv`, 裸指针提取接口如何静态保证与脏页标记绑定? 待决.

### Q5 视图发布与回收 (并发协议)
- **各实现做法**:
  - **QEMU (方案 c: RCU + 引用计数 + vCPU inhibit)**: 写者持 BQL 修改 `MemoryRegion` 树, 在 `transaction_commit` 中先通知 listeners 再 `qatomic_rcu_set` 发布 `FlatView`; 瞬时读者持 RCU 读锁, 长寿命读者 (`address_space_map`/`MemoryRegionCache`) 增加 `FlatView` 与 `mr->owner` (QOM) 引用; 旧 `FlatView` 与 `RAMBlock` 经 `call_rcu` 延迟 `munmap` (`qemu/system/memory.c:293-321,1085-1175`, `physmem.c:2579-2625`). 但 `RAM_RESIZEABLE` 与 `virtio-mem` 实际预留 `max_length` VA 不 `munmap` (`physmem.c:2018-2070`, `virtio-mem.c:473-484`). 重叠删建 KVM slot 时触发 `accel_ioctl_inhibit_begin/end` 踢停并阻塞全部 vCPU ioctl (`qemu/accel/kvm/kvm-all.c:1904-1973`).
  - **Cloud Hypervisor (方案 b + 实际上永不移除 RAM)**: `GuestMemory` 包装 `GuestMemoryAtomic<GuestRegionCollection<GuestRegion>>` (`ArcSwap`), `add_region` 原子替换集合后同步回调 `Weak<dyn GuestMemoryNotification>` (`cloud-hypervisor/vm-allocator/src/guest_memory.rs:454-518`). 生产代码**从未调用 `remove_region`**, RAM 永不 `munmap`; 仅 VFIO BAR / `virtio-pmem` 在 PCI 热拔停机后于 `Drop` 中先删 memslot 再 `munmap` (`cloud-hypervisor/vmm/src/device_manager.rs:5577-5839`).
  - **Firecracker (方案 d: VA 与 VM 同寿)**: 全部 Guest RAM (DRAM + `virtio-mem`) 在启动/恢复时一次性注册, 运行期只读零 `munmap`, 页面回收全在原 VA 内原位 `madvise` / `MAP_FIXED` 替换 (`firecracker/src/vmm/src/vstate/memory.rs:305-317,762-861`). 独立设备内存 (`pmem`/VFIO BAR) 不进 `GuestMemoryMmap`, 热拔时先删 KVM slot (借 KVM SRCU) 再 `munmap` (`pmem/device.rs:286-290`, `vfio.rs:1255-1279`).
  - **crosvm (静态 RAM 方案 d + 局部特化 P3 屏障, 无 `virtio-mem`)**: `GuestMemory` 为启动后完全不可变的 `Arc<[MemoryRegion]>` (sealed memfd + `MAP_SHARED`, 沙箱子进程经 `fork` 继承相同 HVA), 无 RAM 热插拔, 运行期零 `munmap`, 回收仅原地 `MADV_REMOVE` / `PUNCH_HOLE` (`crosvm/vm_memory/src/guest_memory.rs:288-292`, `guest_memory/sys/linux.rs:48-70`). 动态设备内存不进 `GuestMemory`, 由主进程 `KvmVm::mem_regions` 独占 `Box<dyn MappedRegion>`, 注销时经 `Tube` 同步 RPC 在主进程先删 KVM slot 再 `munmap` (或 `MemoryMappingArena::remove` 以匿名只读 `MAP_FIXED` 覆盖触发 `mmu_notifier`), 不抑制 vCPU (`crosvm/hypervisor/src/kvm/mod.rs:322-332,857-879`, `base/src/sys/linux/mmap.rs:789-791`, `vm_control/src/lib.rs:1046-1088`). 长寿命读者 (`SplitQueue`, `UringReactor` 取消期保活至 CQE) 均持 `Arc` 克隆 (`crosvm/cros_async/src/sys/linux/uring_executor.rs:302-326,410-416`). 针对 P3 屏障各自特化: `vmm-swap` 走 stop-the-world (`VcpuSuspendGuard` + `SIGSTOP`, `crosvm/swap/src/processes.rs:45-74`), CoIOMMU + balloon 走同步 `UnpinRequest` 阻断丢页 (`crosvm/devices/src/pci/coiommu.rs:487-536`), 软件 `virtio-iommu` export 实现了双向 eventfd 屏障但当前树无调用方且存在泄漏/死锁/挂起风险 (`crosvm/devices/src/virtio/iommu.rs:625-635`, `ipc_memory_mapper.rs:214-222,314-328`, 详见 `memory-survey/crosvm.md`).
  - **vm-memory `GuestMemoryAtomic`**: `ArcSwap::store` 经 `Debt::pay_all` 将活跃借用转为强引用后立刻返回, **不阻塞等待旧读者退出**, 无排空屏障; 裸 HVA 逃生口脱离 `Arc` 保活 (`arc-swap-1.9.3/src/debt/mod.rs:81-114`, `vm-memory-0.18.0/src/atomic.rs:145-147`).
- **Linux / 规范约束**:
  - KVM 用 `slots_lock` 串行写、`kvm->srcu` 保护读 (x86 vCPU 进 guest 前放 SRCU 锁, exit 后重获, `linux/arch/x86/kvm/x86.c:8355,8554`), 并等待 `mmu_notifier` 活跃计数归零 (`kvm_main.c:1636-1651`).
  - `DELETE`/`MOVE` 分两阶段: Phase 1 设 `KVM_MEMSLOT_INVALID` + `synchronize_srcu_expedited` + 清 SPTE 刷 TLB; Phase 2 安装空/新 slot + 二次 SRCU 同步 (`kvm_main.c:1824-1897`).
  - **关键观察**: Phase 1-2 间常规 TDP 页故障返回 `RET_PF_RETRY` 重试 (`mmu.c:4794-4799`), 但 x86 指令模拟器路径因历史 ABI 将 `KVM_MEMSLOT_INVALID` 兜底转为 **`KVM_EXIT_MMIO`** (`x86.c:5146-5188`); `DELETE+CREATE` 间隙或 `MOVE` 目标 GPA 同样抛出 `KVM_EXIT_MMIO` (`mmu.c:4784-4785`). 仅在保留 memslot 上做 `madvise` 丢页则经 `mmu_notifier` 自动清 EPT, 不产生 MMIO exit (`api.rst:1414-1417`).
- **对我们的含义**:
  - 四大 VMM 在实际 RAM 收缩上高度趋同: 均不动态 `munmap` 已分配 RAM VA (方案 d 特性), 显著简化 I3; 差异在于是否允许运行期追加新 RAM 区 (如 ACPI DIMM 热插 -> 仅增发布无需回收旧 RAM 映射) 以及如何回收热拔设备 BAR/pmem (不在通用 DMA 视图内时仅靠 KVM SRCU, 若允许 P2P DMA 则需同步解除).
  - crosvm 补充了 P3 屏障的直接正反案例: 一旦涉及跨访问者回收 (`vmm-swap`、CoIOMMU balloon、软件 IOMMU export), 方案 (d) 自身不足以提供 P3 屏障, 而分散特化四套屏障导致组合缺口 (`NoIommu` VFIO 与 balloon 未互斥、`VfioDmabufUnmap` 未调 `vfio_dma_unmap`、`unref_resource` 吞错继续 `rutabaga.unmap`), 且阻塞等待慢/崩溃客户端的 eventfd 屏障违背局部故障隔离; 同时 `UringReactor` 取消期保活 `_mem` 至 CQE、`KvmVm` 以 `Box<dyn MappedRegion>` 所有权与字段析构序守卫 P2 以及 `MAP_FIXED` 匿名覆盖避开过渡期 MMIO 空洞均值得参考.
  - 凡涉及 "重叠 `DELETE + CREATE`" 的 memslot 替换, KVM 自身 SRCU 无法屏蔽过渡期 MMIO exit, 外壳必须抑制/暂停 vCPU (类似 QEMU `accel_ioctl_inhibit`) 或等待 guest 确认下线 (I4).
- **尚存疑点**:
  - 候选方案 (a)/(b)/(c)/(d) 的最终组合 (例如: RAM 走预留 VA + 仅增原子发布, 还是纯预留冻结布局; BAR/pmem 走独立不进 `GuestMemory` + SRCU) 留待 M2 试验台 S3/S4 验证后在决策门选定.

### Q6 KVM memslot 策略
- **各实现做法**:
  - **QEMU**: `FlatView` RAM/ROMD 经页内缩对齐后映射为 memslot; `virtio-mem` 默认 1 slot, 可选 `dynamic-memslots` 按 `>= 1 GiB` 不可合并 alias 按需启停 (`qemu/hw/virtio/virtio-mem.c:87,376-460,1348-1397`). 查 `KVM_CAP_NR_MEMSLOTS`, 并在 `memory-device.c` 同时核算 KVM 与 vhost 槽位预算, 满时 `abort()` (`qemu/accel/kvm/kvm-all.c:214-319`, `qemu/hw/mem/memory-device.c:85-202`). 修改 `KVM_MEM_READONLY` 先删后建. slot ID 线性搜空槽动态分配, 不持久化. VFIO BAR 预留 `PROT_NONE` 对齐至 `MIN(pow2ceil(size), 1 GiB)` (`qemu/hw/vfio/region.c:383-415`).
  - **Cloud Hypervisor**: 每 `GuestRegion` 1 slot, `virtio-mem` 启动注册单一大 slot (`cloud-hypervisor/vmm/src/memory_manager.rs:2456-2487`); 未查 `KVM_CAP_NR_MEMSLOTS`; BAR 移动先删后建不暂停 vCPU (`guest_memory.rs:278-321`). slot ID 用递增器 + free list, 但恢复时既未重放也未重置, 造成永久泄漏 (`memory_manager.rs:2346-2352`).
  - **Firecracker**: DRAM 每区 1 slot; `virtio-mem` 均分多 slot (默认 128 MiB/slot, 要求整除 `total_size`、为 `block_size` 与 `64 * host_page_size` 倍数以字对齐脏页位图, `firecracker/src/vmm/src/vmm_config/memory_hotplug.rs:59-102`). 查 `KVM_CAP_NR_MEMSLOTS`, 但 `next_kvm_slot` 永不回收且越界检查有 bug (`vm.rs:448-458`). VFIO BAR 走 KVM `MOVE` 不暂停 vCPU. **不持久化 slot ID, 恢复时按序重算** (`vm.rs:555-577`). HVA 统一 2 MiB 对齐 (`memory.rs:42,127-248`).
- **Linux / 规范约束**:
  - `KVM_SET_USER_MEMORY_REGION(2)` 仅支持 `CREATE`/`DELETE`/`MOVE`/`FLAGS_ONLY`, **不存在换后备或 resize 或切 `READONLY` 的原子替换** (一律 `-EINVAL`, `linux/virt/kvm/kvm_main.c:2089-2126`, `api.rst:1407-1409`).
  - `KVM_CAP_NR_MEMSLOTS`: Linux 7.4 x86 上限 32764 (老核 509), 单 slot 最大 `(1<<31)-1` 页 (~8 TiB) (`include/linux/kvm_host.h:579,714-715`).
  - 大页对齐: x86 要求 `(base_gfn ^ (hva >> PAGE_SHIFT))` 低 21/30 位为 0, 否则**整 slot** 禁用 2 MiB / 1 GiB 大页 (`linux/arch/x86/kvm/x86.c:10215-10244`).
  - 默认 `KVM_X86_QUIRK_SLOT_ZAP_ALL` 导致任意单 slot `DELETE`/`MOVE` 清空全 VM 所有 EPT (`api.rst:8740-8748`, `mmu.c:7720-7741`), 需用 `KVM_CAP_DISABLE_QUIRKS2` 关闭.
  - `KVM_MEM_GUEST_MEMFD` slot 不可移动或修改, 不兼容 `LOG_DIRTY_PAGES`/`READONLY`; 私有/共享属性内核无 get 接口须用户态自记 (`api.rst:6458-6459`, `kvm_main.c:1607-1618,2112-2114`).
- **对我们的含义**:
  - `virtio-mem` 槽位粒度呈现三种策略: (1) 单大 slot + 块 discard (省槽但无 EPT 隔离), (2) 粗粒度动态 slot (Firecracker 128 MiB / QEMU `>= 1 GiB`, 兼顾 EPT 隔离、槽位预算与脏页位图内存), (3) 按 2 MiB 块拆 slot (易耗尽老核/vhost 槽位且放大 `SLOT_ZAP_ALL` 开销).
  - 规划层应保证 GPA 与 HVA 低 21 (条件允许时 30) 位对齐, 并按 `64 * host_page_size` 对齐以利脏页字合并; 外壳需查询 `KVM_CAP_NR_MEMSLOTS` 并考虑关闭 `KVM_X86_QUIRK_SLOT_ZAP_ALL`.
- **尚存疑点**:
  - **报告间分歧 (slot ID 重放 vs 重算)**: Cloud Hypervisor 的泄漏教训与 Linux dirty log/ring UAPI 支持记录重放 (H4); Firecracker 则刻意不持久化 slot ID 以免篡改快照造成状态不一致. 我们是否记录 slot ID 并以反序列化纯校验守护一致性, 留待决策.
  - `virtio-mem` 采用单 slot 还是粗粒度动态 slot, 留待 M2 试验台 S8 实测后在决策门选定.

### Q7 动态变化的种类与语义
- **各实现做法**:
  - **启动布局**: 三者均在启动期无 guest 握手构建, 失败即中止启动.
  - **ACPI DIMM 热插拔**: Firecracker 不支持; Cloud Hypervisor 仅支持扩容且已弃用、后段失败无回滚 (`cloud-hypervisor/vmm/src/memory_manager.rs:3087-3109`); QEMU 支持插拔 (`_EJ0` 触发卸载), 但进入 `MemoryListener` 后无事务回滚 (VFIO/KVM 失败杀 VM, `qemu/hw/vfio/listener.c:653-660`).
  - **`virtio-mem` 块插拔**: 宿主改 `requested_size` + config 中断, guest 异步发 `PLUG`/`UNPLUG`/`UNPLUG_ALL`/`STATE`.
    - Plug: QEMU 按 "prealloc -> 动态 memslot -> VFIO `notify_populate` (任一失败全链路回滚并返回 `BUSY`) -> 更新位图 -> `ACK`" (`qemu/hw/virtio/virtio-mem.c:486-522`); Firecracker 按 slot 切换 `mprotect` + KVM slot (两步互为回滚) 再提交位图 (`firecracker/src/vmm/src/devices/virtio/mem/device.rs:514-573`); Cloud Hypervisor 改位图后循环 DMA map 且失败不回滚 (`cloud-hypervisor/virtio-devices/src/mem.rs:521-549`).
    - **Unplug 顺序分歧**: Firecracker 顺序为 "删 KVM slot -> `mprotect(PROT_NONE)` -> 更新位图 -> `discard_range`" (无 VFIO 共存); **QEMU (`qemu/hw/virtio/virtio-mem.c:473-484`) 与 Cloud Hypervisor (`cloud-hypervisor/virtio-devices/src/mem.rs:516-559`) 代码均为先 `discard` 再 VFIO `dma_unmap`!** (见下 "尚存疑点" 矛盾分析).
  - **Balloon 充放 / Free Page Reporting / Hinting**: 均不改内存拓扑/KVM memslot, 仅释放宿主页 (`MADV_DONTNEED` / `fallocate(PUNCH_HOLE)` / `MADV_REMOVE`; Firecracker 对快照文件 `MAP_PRIVATE` 用 `MAP_FIXED` 覆映匿名零页导致 VMA 爆炸风险). 面对 VFIO 固定: Firecracker 硬禁止共存, QEMU 静默跳过丢弃 (`virtio_balloon_inhibited`), Cloud Hypervisor 缺失互斥校验 (`cloud-hypervisor/vmm/src/config.rs:3843-3854`). 面对大页: Cloud Hypervisor 按宿主整页排序合并后仅丢整页, QEMU 单槽凑整页易被打断, Firecracker 传统 balloon 1 MiB 批在 2 MiB hugetlbfs 下无法释放反致清零分配页.
  - **`virtio-pmem`**: 三者均独立单 memslot; QEMU 与 Firecracker 在卸载时保证排空 `fsync`/先删 memslot 后 `munmap`; Cloud Hypervisor 热拔时遗漏归还 `mem64_allocator` 地址 (`cloud-hypervisor/vmm/src/device_manager.rs:5749-5827`).
  - **宿主后备 BAR (VFIO BAR)**: 由 guest 写 PCI BAR / MSE 触发重映射, 改变 `FlatView`/KVM memslot (QEMU 含 P2P DMA, Cloud Hypervisor 含 iommufd P2P, Firecracker 不含 P2P). QEMU 用事务 + `accel_ioctl_inhibit` 防过渡空洞; Cloud Hypervisor 与 Firecracker 不停 vCPU 移动 slot 且前者回滚不完整、后者无法交换两 BAR.
- **Linux / 规范约束**:
  - ACPI 6.5 (`PNP0C80`): guest 可能忽略热插 (`acpi_no_memhotplug`) 且 Linux 无热插回滚 (`linux/drivers/acpi/acpi_memhotplug.c:200-202,341-354`); 热拔若不可 offline 则上报 `_OST` 且永不调 `_EJ0`, 规范规定**不得依赖 `_OST`**, `_EJ0` 是唯一安全撤除点 (`specs/acpi-6.5/source/06_Device_Configuration.rst:3944-3956,4376`).
  - Virtio 1.4 (`virtio-mem`) & Linux `virtio_mem.c`: 驱动可永不收敛到 `requested_size` (`virtio-v1.4-cs01.txt:16397-16399`), 遇 `-EBUSY`/`VIRTIO_MEM_RESP_BUSY` 指数退避无限重试, 遇 `ERROR` 置 `broken` 永久停机 (`linux/drivers/virtio/virtio_mem.c:2476-2512`); 设备复位期间**严禁**改变已插块状态与内容 (`16288,16317-16319`); 未协商 `VIRTIO_MEM_F_UNPLUGGED_INACCESSIBLE` 时须允许 guest 读未插块, 协商后严禁访问 (`16377-16385`).
  - Virtio 1.4 (`balloon`): 未协商 `MUST_TELL_HOST` 或在 `PAGE_REPORTING` 模式下, 设备**只能在返回 ack 前**丢弃页 (`10228-10229,10482-10484`); `FREE_PAGE_HINT` 中 guest 可在消费前重用页 (`10340-10416`); 若协商 `PAGE_POISON` 且 `poison_val != 0`, 严禁简单清零丢页 (`10490-10491`).
- **对我们的含义**:
  - 所有 guest 配合型操作必须建模为 "目标态 vs 已确认态" 的异步协议 (归入 `docs/lifecycle.md` 的 "等待 guest" 类), 绝不阻塞 VMM 控制面或 `Pause`/快照; `virtio-mem` 应默认要求 `VIRTIO_MEM_F_UNPLUGGED_INACCESSIBLE`, 并在迁移冻结期回复 `VIRTIO_MEM_RESP_BUSY` 而非 `ERROR`.
  - 事务失败回滚必须由外壳层显式编排 (如 QEMU `virtio-mem` plug 回滚链), 杜绝 Cloud Hypervisor/QEMU 的半提交与 `exit(1)`/`abort()`.
- **尚存疑点**:
  - **显式报告分歧 (`virtio-mem` unplug 顺序)**: QEMU 报告推断 "先 discard 解除进程 PTE 再 VFIO unmap 释 pin, 避免 unmap 后新触碰竞态" (`memory-survey/qemu.md` Q8), 而 Cloud Hypervisor 报告与 Linux 内核调研明确指出 Linux `madvise`/`punch_hole` 不检查 `FOLL_PIN`, 在 unmap 前 discard 会清 PTE 但不还页, 若发生访问将分裂 CPU/DMA 视图 (`memory-survey/linux-specs.md` Q8, `memory-survey/cloud-hypervisor.md` Q7). 推断 (M0 评审补充, 非原始报告结论): unplug 时 guest 已放弃该块, 若 guest 守约则 discard 与 unmap 之间的 CPU/DMA 视图分裂不可观测; 被固定页在 unmap 前仍由 pin 持有, unmap 后才释放, 不构成宿主侧安全问题; 真正危险的是 "有固定却从不 unmap 就丢弃" (如 balloon + VFIO). 两种顺序的取舍 (恶意 guest 在窗口内对已放弃块 DMA 的可观测性, 回收时机, 失败回滚的简单性) 留待 M2 试验台 S6 实测后在决策门选定.

### Q8 DMA 映射与固定
- **各实现做法**:
  - **QEMU**: 四计数器 (`discard_required`, `coordinated_discard_required`, `discard_disabled`, `uncoordinated_discard_disabled`) 区分协同与非协同丢弃 (`qemu/system/physmem.c:4392-4494`), 允许 VFIO Type1/iommufd 与 `virtio-mem` 共存而抑制 balloon. 无 vIOMMU 时普通 RAM 全量映射, `virtio-mem` 经 `RamDiscardManager` (QEMU 11 支持多源 AND 语义兼容 `guest_memfd`) 按 `block_size` 逐块 `dma_map`/`dma_unmap` 并校验 `dma_max_mappings` (`qemu/hw/vfio/listener.c:220-329`). 有 `virtio-iommu` 时设备挂独立 `AddressSpace`, 经 `IOMMUNotifier` 同步映射并独立序列化 (恢复序 `MIG_PRI_VIRTIO_MEM` 先于 `MIG_PRI_IOMMU`, `qemu/include/migration/vmstate.h:174-176`), 但存在 "vIOMMU 未监听 `RamDiscardManager` 导致恶意 guest 先 IOMMU map 再 unplug 产生悬空 pin" 漏洞 (`qemu/hw/vfio/listener.c:99-125`).
  - **Cloud Hypervisor**: 无 vIOMMU 时跳过 `virtio-mem` 静态全量映射改注册 `ExternalDmaMapping` 按 2 MiB 块 map/unmap (`cloud-hypervisor/virtio-devices/src/mem.rs:533-559`); 有 `virtio-iommu` 时独立维护 `IommuMapping`/`IommuState` (`iommu.rs:1054-1063`), 但 vIOMMU + VFIO 活迁移与快照均不支持 (`docs/iommu.md:304-315`). 缺失 balloon + VFIO 互斥检查.
  - **Firecracker**: 仅 Legacy VFIO Type1 全量固定 DRAM, 不支持 `iommufd` 与 `virtio-iommu`, 静态与运行期双向硬禁止 VFIO 与 balloon/`virtio-mem`/pmem 共存 (`firecracker/src/vmm/src/resources.rs:301-350`, `docs/device-passthrough.md:267-298`).
  - **vm-memory 0.18**: 提供 `Iommu` / `Iotlb` (`rangemap`) / `IommuMemory` (仅 `iommu` feature), 无 pinning/VFIO 支持; `IommuMemory` 将脏页写入按 `iova` 索引的独立位图 (仅适于 vhost-user) 且 `virtio-queue` 收集 `VolatileSlice` 后即释放 `IotlbGuard` (`vm-memory-0.18.0/src/iommu.rs:191-202,599-602`, `virtio-queue-0.18.0/src/descriptor_utils.rs:176-182`).
- **Linux / 规范约束**:
  - VFIO type1 与 IOMMUFD 均以 `FOLL_LONGTERM` 长期固定页且**不注册 `mmu_notifier`**, 均**禁止拆分 (bisect) unmap** (`linux/drivers/vfio/vfio_iommu_type1.c:598,1474-1490`, `linux/include/uapi/linux/iommufd.h:316-319`).
  - Linux `madvise(MADV_DONTNEED/MADV_REMOVE)` 与 `fallocate(PUNCH_HOLE)` 均不检查 `folio_maybe_dma_pinned()`, 对固定页调用会清 PTE/移出 pagecache 却不释物理页, 造成 CPU/DMA 视图静默分裂 (`linux/mm/madvise.c:896-901`, `linux/mm/truncate.c:170-178`).
  - 热升级 DMA 移交: 旧式 `VFIO_UPDATE_VADDR` 不校验新 vaddr 指向同一物理后备, `iommufd` 兼容层拒绝实现 (`linux/drivers/iommu/iommufd/vfio_compat.c:297-306`); 新式 IOMMUFD 原生提供 `IOMMU_IOAS_MAP_FILE` (直接映射 memfd) + `IOMMU_IOAS_CHANGE_PROCESS` 原子转移固定页记账 (`linux/include/uapi/linux/iommufd.h:251-276,1197-1216`).
  - Virtio 1.4 (`virtio-iommu`): `domain`/`endpoint`/`bypass` 状态机, 闭区间映射禁止重叠, `UNMAP` 同样**禁止拆分单个已有映射** (`specs-pdf-to-txt/virtio-v1.4-cs01.txt:14915-15063`), `bypass` 在 device reset 时保留 (`14691-14693`).
- **对我们的含义**:
  - I7 是内核不兜底的硬安全红线, 必须在决策层强制: VFIO + balloon 互斥 (对齐 `docs/scope.md` 0.3); VFIO + `virtio-mem` 须按可回收块粒度逐块映射并核算内核 DMA 映射上限, 且先 DMA unmap 再丢页.
  - 两种 DMA 模式统一思路: 模拟设备通过 `vm-memory` `GuestMemory` trait 统一消费 (无 vIOMMU 直通物理视图, 有 vIOMMU 走自定义 `IommuView`, 脏页始终写回物理 GPA 位图而非 IOVA 位图); 硬件直通设备无 vIOMMU 时投影主图 (加 `virtio-mem` 有效块), 有 vIOMMU 时由独立的 `virtio-iommu` 状态机驱动 IOAS.
  - 未来对接 VFIO 应优先面向 VFIO cdev + IOMMUFD (`MAP_FILE` + `CHANGE_PROCESS`), 天然复用 memfd 热升级.
- **尚存疑点**:
  - vIOMMU + `virtio-mem` 组合下如何严格维护 I7 (在 `virtio-mem` unplug 时检查/拒绝被 vIOMMU 映射的 GPA, 还是先吊销对应 vIOMMU 映射)? 以及 `virtio-iommu` `UNMAP` 响应前如何确保模拟设备在途 `VolatileSlice` 已排空? 待决.

### Q9 脏页跟踪
- **各实现做法**:
  - **QEMU**: 四源汇入 `ram_list.dirty_memory[MIGRATION]` 再原子并入 `RAMBlock.bmap`: KVM 位图 (优先 `MANUAL_DIRTY_LOG_PROTECT2` + `INITIALLY_SET`, 发送 chunk 前调 `KVM_CLEAR_DIRTY_LOG`) 或 dirty ring (后台 `kvm-reaper` 持 `kvm_slots_lock` 至 `RESET` 完成 + 同步 kick 刷 PML + backup bitmap), 用户态写 (`invalidate_and_set_dirty`), vhost 共享 log, VFIO 三段区间硬件日志 (`qemu/accel/kvm/kvm-all.c:861-1371`, `qemu/migration/ram.c:820-1077`, `qemu/hw/vfio/listener.c:806-1250`). 开启前 `rb->bmap` 全置 1; 关闭时若 VM 停机则推迟. 冻结布局分散在 `qdev-monitor` 与 `virtio-mem`, 未拦 guest BAR 移动.
  - **Cloud Hypervisor**: 四源并集: KVM 位图 + `AtomicBitmap` (外加 `readv`/块 I/O 手动 `mark_dirty`) + vhost-user 轮换 sealed `memfd` (用 `VolatileSlice` 防恶意后端 UB) + VFIO migration v2 DMA logging (`cloud-hypervisor/vmm/src/memory_manager.rs:3984-4051`, `virtio-devices/src/vhost_user/vu_common_ctrl.rs:932-1073`). 第 0 轮全量前开启; 停机后在 `vm.snapshot()` 排空外部后端**之后**补做一轮 `vm.dirty_log()` (`cloud-hypervisor/vmm/src/lib.rs:1898-1914`). 经 `VmOwnership::Migration` 所有权转移冻结控制面布局变更.
  - **Firecracker**: 静态开关 (`track_dirty_pages` 启动固定), 两源并集 (KVM 位图 + `AtomicBitmap`, 含 `GuestMemorySliceMut::commit_dirty` 延迟刷回); 停机先 `prepare_save` 排空异步 worker 再 `commit_dirty` 再 `take_dirty_bitmap`; **失败必调 `store_dirty_bitmap` 写回防丢脏** (`firecracker/src/vmm/src/vstate/vm.rs:619-663,722-753`, `persist.rs:148-184`). 曾插 VFIO/vhost-user 置 `can_create_diff_snapshots = false` 直至全量快照刷新 (`lib.rs:470-521`).
  - **vm-memory 0.18**: `AtomicBitmap` 逐 bit `SeqCst` `fetch_or`, 无运行期开关, `enlarge` 需 `&mut self`; 写入先改 RAM 后标脏; `ReadVolatile` 失败标全切片; 裸指针逃生口不自动标脏 (`vm-memory-0.18.0/src/bitmap/backend/atomic_bitmap.rs:41-96`, `io.rs:227-251`).
- **Linux / 规范约束**:
  - `KVM_SET_USER_MEMORY_REGION` 开启 `KVM_MEM_LOG_DIRTY_PAGES` (非 `INITIALLY_SET`) 在返回前同步写保护并 `kvm_flush_remote_tlbs_memslot` (`linux/arch/x86/kvm/x86.c:10378-10438`); 必须使用 `KVM_CAP_MANUAL_DIRTY_LOG_PROTECT2` (v1 有严重 bug, `api.rst:8438-8442`).
  - 完整性顺序: 手动模式下须先 `KVM_CLEAR_DIRTY_LOG` 重保护并刷 TLB 再读页 (`linux/virt/kvm/kvm_main.c:2414-2448`); 删 slot 或关日志会立刻释放位图并丢失未采集脏位 (`kvm_main.c:1699-1700,1766-1767`).
  - x86 dirty ring 与 dirty bitmap **互斥** (创建 vCPU 前静态启用), 读 ring 不会刷 PML 须发信号踢 vCPU, 读页前须 `KVM_RESET_DIRTY_RINGS` (`api.rst:8897-8968`, `linux/arch/x86/kvm/Kconfig:27-28`).
  - IOMMUFD `IOMMU_HWPT_GET_DIRTY_BITMAP` 不可切开脏大页 IOPTE, 失败后脏态未知需重启跟踪 (`linux/include/uapi/linux/iommufd.h:875-879`).
- **对我们的含义**:
  - 完整性依赖四条铁律: (1) 开启边界: 首轮全标脏或先启全部源跟踪再扫描; (2) 采集顺序: 先清位/重保护/刷 TLB (KVM) 与先快照清零 (用户态位图) 再读页, 失败时写回脏位防丢页; (3) 停机收尾: 停 vCPU 并排空全部用户态/外部异步 I/O 刷出本地脏缓冲后再做最终采集; (4) 在纯决策层状态机 (类似 `VmOwnership` + `DirtyTracking` 状态) 统一冻结所有拓扑与 populated 变更 (包含 guest BAR 移动与 `virtio-mem` 返 `BUSY`).
  - 可自定义支持运行期原子使能开关与按 word 合并掩码的 `Bitmap` 实现接入 `vm-memory`, 避免 `AtomicBitmap` 逐 bit `SeqCst` 与动态开关重建 region 的在途写漏记风险.
- **尚存疑点**:
  - KVM 侧采用 `MANUAL_DIRTY_LOG_PROTECT2` 作为默认还是同步规划 dirty ring (需在创建 vCPU 前静态决策)? 如何在 TLA+ 中形式化 "动态开启跟踪时已持 `VolatileSlice` 的在途用户写" 边界? 待决.

### Q10 快照、迁移与热升级
- **各实现做法**:
  - **Cloud Hypervisor**: 本地快照三文件 (`config.json`, `state.json`, `memory-ranges`), `SkipPersisted` 跳过未插 `virtio-mem` 块与硬链接常规共享文件, 支持 `FICLONE` + `/proc/self/pagemap` 增量重快照与 `SEEK_DATA/SEEK_HOLE` 稀疏拷贝 (`cloud-hypervisor/vmm/src/memory_manager.rs:1246-1283,3847-3980`, `pagemap.rs:24-60`). 恢复支持 Copy / CoW (`MAP_FIXED` 在注册 memslot 前) / UFFD 按需; 本地热升级 (`memory_mode=memfds`) 经 UDS `SCM_RIGHTS` 传 `(slot, fd)` + `Config` -> 源端暂停排空 -> `State` -> `Complete` (`cloud-hypervisor/vmm/src/lib.rs:1084-1166,1758-1977`).
  - **Firecracker**: 状态文件 (`bitcode` + magic + SemVer + CRC64 + 10 MB 限额) + 无头稀疏内存文件 (Full/Diff 均用 `seek` 跳空洞与未插 slot); `SharedMemfd` 单一 sealed memfd 内部布局与快照文件逐字节一致, UDS 传 JSON `Vec<GuestRegionMapping>` + `[uffd, memfd]` (`firecracker/src/vmm/src/snapshot/mod.rs:68-232`, `mem_backend.rs:26-136`). 恢复入口先跑纯函数 `snapshot_state_sanity_check` + `VirtioMemState::validate_layout`, 再建映射 -> 注册全部 memslot (在 `create_vcpus` 之前避开 Linux 6.18 SRCU 延迟) -> 恢复 vCPU/KVM 状态 -> 最后恢复设备 (`firecracker/src/vmm/src/builder.rs:549-677`, `persist.rs:311-371`).
  - **QEMU (交叉证据)**: 按 `RAMList` 导出并借 `RamDiscardManager` 跳未插块; `virtio-mem` 在 RAM 传输前先做 `early_migration` 传递 `size` 与 `bitmap`; CPR-transfer 跨进程经 `memfd` 移交并支持 VFIO `cpr_remap` (`qemu/hw/virtio/virtio-mem.c:1285-1309`, `qemu/system/physmem.c:2439-2530`).
- **Linux / 规范约束**:
  - 恢复期初始 memslot 应集中在任何 `kvm_io_bus_register_dev` 调用 (`KVM_CREATE_IRQCHIP`, `KVM_CREATE_PIT2`, `KVM_IOEVENTFD`) 之前注册: Linux 6.18+ 这些调用以 `call_srcu` 发起普通宽限期, 紧随其后的 memslot 更新 (`synchronize_srcu_expedited`) 无法提前唤醒已挂在定时器上的 `process_srcu`, 即使没有任何读者也要等待 2~3 个 jiffies (`HZ=1000` 为 2~3 ms, `HZ=100` 为 20~30 ms). Intel VMX 与开启 AVIC 的 AMD 在创建首个 vCPU 时会注册 APIC access page 私有 memslot, 调序只会把这次等待转移到 `create_vcpu(0)` (见附 2).
  - IOMMUFD `IOMMU_IOAS_MAP_FILE` + `IOMMU_IOAS_CHANGE_PROCESS` 允许热升级时直接移交 memfd 映射而无需重新 pin (见 `memory-survey/linux-specs.md` Q8/新发现).
- **对我们的含义**:
  - 纯数据 (`MemoryPlan`, 资源账本, `virtio-mem` 块位图, `IommuState`) 与所有者 (`Backing` fd/mmap, `KvmVm`, `Uffd`, `Ioas`) 的切分与 `docs/lifecycle.md` 完全一致.
  - 恢复序列呈现明确偏序: 反序列化并纯函数校验跨组件一致性 (仿 `validate_layout`) -> 重建/接收后备映射并装填数据 (CoW/Copy) -> 在创建 vCPU 前注册全部 memslot -> 恢复 vCPU/KVM 状态 -> 恢复设备与 DMA 映射 -> 停在 `Paused`.
  - "单/每区 sealed memfd 与快照文件同偏移布局" 可统一本地快照与 fd handover 热升级的数据布局.
- **尚存疑点**:
  - 本地快照采用单内存文件 (Firecracker/Cloud Hypervisor) 还是按后备分文件? 是否需要从第一天起预留 `SEEK_DATA/SEEK_HOLE` 稀疏导出和 CoW 重快照能力? 待决.

### Q11 资源记录
- **各实现做法**:
  - **Cloud Hypervisor**: 混合策略 — RAM GPA、PCI BDF/BAR、`virtio-pmem` GPA 记录于 `MemoryManagerSnapshotData` / `DeviceTree` 并在恢复时重放; 但 PCI segment 窗口边界、平台 MMIO 地址与传统 IRQ/GSI 在恢复时重算 (高度依赖初始化顺序与 `phys_bits`), 而 KVM memslot ID 既未重放也未重置导致泄漏 (`cloud-hypervisor/vmm/src/memory_manager.rs:1081-1154,2346-2352`, `device_manager.rs:1185-1411,5347-5383`).
  - **Firecracker (交叉证据)**: 序列化全部区域 GPA 与 4 个地址分配器 (`ResourceAllocatorState`), 但不持久化 KVM slot ID 与 GSI 分配器, 恢复时按设备/区域顺序重算 (`firecracker/src/vmm/src/vstate/resources.rs:114-161`, `vm.rs:555-577`).
  - **QEMU (交叉证据)**: 迁移强制校验 `virtio-mem` 等设备 GPA/块大小一致, KVM slot ID 运行时动态重算 (`qemu/hw/virtio/virtio-mem.c:1198-1243`, `accel/kvm/kvm-all.c:283-319`).
- **Linux / 规范约束**:
  - 架构固定保留区包含: x86 低端引导/EBDA、32-bit PCI/ECAM/IOAPIC/LAPIC 洞、KVM 3 页 TSS + 1 页 identity map (`linux/Documentation/virt/kvm/api.rst:1451-1468`), 以及 AMD HyperTransport `1012 GiB..1 TiB` 保留洞 (`cloud-hypervisor/arch/src/x86_64/layout.rs:128-129`).
  - ACPI `PNP0C80` `_CRS` 与 `virtio-mem` 协议禁止运行期/跨复位改变已暴露 GPA 布局; KVM UAPI 在脏页位图/ring 中直接使用 slot ID (`memory-survey/linux-specs.md` H4).
- **对我们的含义**:
  - Cloud Hypervisor 的半重放半重算暴露了初始化顺序耦合、`phys_bits` 漂移与 slot ID 泄漏三类脆弱性; 将架构固定保留区、动态分配窗口、RAM/设备 GPA、GSI 与 slot ID 统一记录在 `primitive` 的 `RangeLedger`/`IdLedger` 中精确重放, 并在反序列化入口做纯校验, 可同时满足重放一致 (I6) 与抗损坏状态.
- **尚存疑点**:
  - 反序列化校验应采取 "只重放设备/区域记录重建账本" (类似 Firecracker 避免双份状态矛盾) 还是 "持久化账本并交叉校验" (类似 `validate_layout`)? 待决.

### Q12 形式化切分
- **从五份调研汇总的切分证据**:
  - **纯决策层 (无 I/O、无 `vm-memory` 复杂迭代器、简单数据结构 + 有界控制流)**:
    - 适合放入纯决策层并用性质测试 + 未来 Kani/Verus 覆盖的对象: 内存图与 `RangeLedger`/`IdLedger` 账本重放 (I1/I6)、"host bridge 窗口约束 + BAR 对称冲突排除" 解码函数 (I8)、内存图到 memslot / VFIO / vhost-user 视图的投影与事务 diff (含 `requires_vcpu_inhibit` 重叠判定与 `64*page` / 大页对齐校验, I2)、配置兼容性与固定/丢弃互斥校验 (VFIO vs balloon, I7)、反序列化跨组件投影一致性校验 (参考 Firecracker `VirtioMemState::validate_layout`, `firecracker/src/vmm/src/devices/virtio/mem/persist.rs:38-94`)、脏页位图范围算术 (参考 Firecracker `DirtyPages` 与 `set_bits` 的现有 Kani 证明, `firecracker/src/vmm/src/vstate/memory_slice.rs:309-358`, `memory.rs:3179-3216`).
    - 关键反面经验: `virtio-queue 0.18` 的 Kani 证明被迫手写 `SingleRegionGuestMemory` 绕开 `vm-memory` 的 `binary_search` 循环与 `check_range` 通用迭代器 (`virtio-queue-0.18.0/src/queue/verification.rs:327-367`), 印证纯决策层必须与 `vm-memory` 类型彻底隔离.
  - **并发协议层 (适合先写 TLA+ 规约并用 TLC 模型检查)**:
    - (1) Q5 视图发布与回收 (以及重叠 `DELETE+CREATE` 时的 vCPU inhibit 握手, I3);
    - (2) Q7/Q8 异步插拔协议 (`virtio-mem` / ACPI `_EJ0` / balloon, 涵盖 guest 永不响应、先 DMA unmap 再 discard、VFIO+vIOMMU 协同与失败回滚, I4/I7);
    - (3) Q9 脏页跟踪协议 (开启边界与在途用户写、先清位/重保护再读页、停机排空与写盘失败写回、迁移期冻结布局, I5);
    - (4) Q10 热升级提交点与 fd 移交 (`IOMMU_IOAS_CHANGE_PROCESS` / memfd).
  - **外壳层 (薄 OS/KVM 副作用与适配层)**:
    - `mmap`/`munmap`/`madvise`/`fallocate`/`mprotect`/`memfd_create` + `F_SEAL_*`; KVM `KVM_SET_USER_MEMORY_REGION(2)` / `GET/CLEAR_DIRTY_LOG`; VFIO/IOMMUFD `MAP_FILE`/`UNMAP`/`CHANGE_PROCESS`; `vm-memory 0.18` trait 薄适配实现 (含显式标脏与 Clippy 封禁误标脏方法).
- **尚存疑点**:
  - 形式化边界如何刻画外部不可信进程 (vhost-user) 与内核行为假设 (KVM `mmu_notifier`, SRCU, `FOLL_PIN`) 作为 TLA+ 环境公理? 待 M3 规约阶段细化.

## 3. 假设 H1-H5 的证据

| 假设 | 支持证据 | 反对 / 限制证据 | 结论 |
| :--- | :--- | :--- | :--- |
| **H1**: 预留 VA 与 VM 同寿, 不 `munmap`, 回收靠丢页 + memslot 变更 | Firecracker 对全部 Guest RAM (含 `virtio-mem`) 零运行期 `munmap` (`firecracker/src/vmm/src/vstate/memory.rs:305-317`); Cloud Hypervisor 生产代码从不调用 `GuestMemory::remove_region` (`cloud-hypervisor/vm-allocator/src/guest_memory.rs:499`); QEMU `RAM_RESIZEABLE` 与 `virtio-mem` 均预留 `max_length` VA (`qemu/system/physmem.c:2018-2070`, `virtio-mem.c:473-523`); KVM `mmu_notifier` 自动将 `madvise` 同步到 EPT (`linux/Documentation/virt/kvm/api.rst:1414-1417`); `vm-memory` `build_raw(owned=false)` 原生兼容外部长寿映射 (`vm-memory-0.18.0/src/mmap/unix.rs:181-202`). | (1) 不覆盖未知上限的动态新增 RAM (ACPI DIMM 热插) 与热拔独立设备内存 (`pmem`/VFIO BAR 在 QEMU/CH/FC 均运行期 `munmap`, `qemu/hw/vfio/region.c:300-303`, `firecracker/src/vmm/src/vfio.rs:1255-1279`); (2) Firecracker 用 `mprotect(PROT_NONE)` 封锁未插槽会因恶意 guest 诱发 SIGSEGV (`firecracker/docs/memory-hotplug.md:291-295`); (3) 存在 VFIO/IOMMUFD 固定时必须先 DMA unmap 再丢页 (`linux/mm/madvise.c:896-901`); (4) `MAP_PRIVATE` 快照文件上用 `MAP_FIXED` 丢页会爆 `max_map_count` (`firecracker/src/vmm/src/vstate/memory.rs:801-858`). | **待试验台验证** (对主 RAM/virtio-mem 强支持, 需在 S3/S6 验证与新增区域、VFIO 固定及错误隔离的配合) |
| **H2**: 不引入优先级叠加; 宿主不重叠 + guest BAR 窗口约束与对称冲突排除 | PCIe 7.1 禁止 BAR 重叠且无冲突优先级 (`specs-pdf-to-txt/NCB-PCI_Express_Base_7.1.txt:66404-66406,107032-107037`), 桥窗口外为 UR 读全 1 / 写忽略 (`48702-48703,48865-48895`), `7.7.2` 保证 MSI-X 4 KiB 隔离 (`71995-72001`); KVM 拒绝 memslot 重叠 (`linux/virt/kvm/kvm_main.c:2128-2130`); QEMU 叠加绝大多数来自旧芯片组, 且自由叠加引发 `bit 63` 等特判 (`qemu/hw/vfio/listener.c:86-92`); CH/FC/vm-memory 均无优先级叠加, 且 CH/FC 逐个移动 BAR 无法交换地址反衬整体纯函数解码优势 (`firecracker/docs/device-passthrough.md:288`). | (1) CH/FC 对冲突 BAR 采用 "拒绝并回滚保持旧地址" 而非对称排除 (`cloud-hypervisor/pci/src/bus.rs:255-274`); (2) 若未来支持 `< 4 KiB` sub-page VFIO BAR 或硬件 quirk, 需按段拆分或全陷入处理 (`qemu/hw/vfio/pci.c:1364-1415`). | **支持** (并在 S1 验证纯函数解码与 memslot 投影) |
| **H3**: 采用 `vm-memory 0.18` 作为访问层, 自有模型负责布局、事务与记录 | `vm-memory` 定位就是消费者访问接口 (`vm-memory-0.18.0/DESIGN.md:11-17`); `linux-loader 0.14` 与 `virtio-queue 0.18` 公共 API 直接绑定其 trait (`linux-loader-0.14.0/Cargo.toml:57-58`, `virtio-queue-0.18.0/Cargo.toml:47-48`); Cloud Hypervisor 与 Firecracker 均已升级 `0.18.0` 并外包自定义区域管理 (`cloud-hypervisor/Cargo.toml:108`, `firecracker/src/vmm/Cargo.toml:56-59`). | (1) 0.16->0.17->0.18 连续破坏性重构 (`vm-memory-0.18.0/CHANGELOG.md:3-88`); (2) `ReadVolatile` 失败标脏全切片被 Firecracker 用 Clippy 全仓封禁 (`firecracker/src/vmm/clippy.toml:9-20`); (3) `copy_slice` >8B 非 volatile (`vm-memory-0.18.0/src/volatile_memory.rs:1402-1420`); (4) `AtomicBitmap` 逐 bit `SeqCst` 且不可动态开关, `IommuMemory` 绑定 IOVA 位图; (5) `GuestMemoryMmap` 阻碍 Kani 证明 (`virtio-queue-0.18.0/src/queue/verification.rs:327-367`). | **支持 (限定为薄 trait 适配层)**, 不采用其具体后端/位图/IOMMU 结构, 不引入纯决策层 |
| **H4**: slot ID 与 GPA 分配作为记录重放, 不在恢复时重算 | GPA 分配在 QEMU/CH/FC 均需恢复一致 (`qemu/hw/virtio/virtio-mem.c:1198-1243`, `cloud-hypervisor/vmm/src/memory_manager.rs:1081-1154`, `firecracker/src/vmm/src/vstate/resources.rs:117-126`); Cloud Hypervisor 未重放 slot ID 导致永久泄漏, 未记录平台 MMIO/IRQ 耦合初始化顺序 (`memory_manager.rs:2346-2352`, `device_manager.rs:1337-1411`); KVM UAPI 在 dirty log/ring 中直接使用 slot ID (`linux/Documentation/virt/kvm/api.rst:367,5078,8899`). | Firecracker 刻意不持久化 slot ID 与 GSI 分配器, 恢复时按序重算, 以避免被篡改快照导致分配器与设备记录矛盾 (`firecracker/src/vmm/src/vstate/resources.rs:114-115`, `vm.rs:555-577`); QEMU 亦动态分配 slot ID (`qemu/accel/kvm/kvm-all.c:283-319`). | **支持 (GPA 强支持; slot ID 支持但须配反序列化一致性校验, 待 M0 评审确认)** |
| **H5**: vIOMMU 映射表是 guest 驱动的独立状态, 不并入主内存图 | QEMU (`virtio_iommu` 独立 `AddressSpace` + `VMState` + 显式恢复序, `qemu/hw/virtio/virtio-iommu.c:407-472,1621-1695`), Cloud Hypervisor (`IommuMapping`/`IommuState` 独立序列化, `cloud-hypervisor/virtio-devices/src/iommu.rs:1054-1063,1240-1319`), `vm-memory 0.18` (`GuestMemoryBackend` 与 `GuestMemory`/IOMMU 分层, `vm-memory-0.18.0/src/iommu.rs:395-402`), Virtio 1.4 (`5.13` 独立状态机) 与 Linux IOMMUFD (`IOAS` 解耦于 KVM) 全部一致支持. | 无反对证据 (Firecracker 不支持 `virtio-iommu`, 不足以判断). | **支持** |

## 4. 已知缺陷与痛点

### 发布与回收
- **无确定性回收点与裸指针逃逸**: `vm-memory` `GuestMemoryAtomic::replace()` 不等旧读者退出且无排空屏障, 裸 HVA 逃逸脱离 `Arc` 保活 (`arc-swap-1.9.3/src/debt/mod.rs:81-114`, `vm-memory-0.18.0/src/mmap/unix.rs:317,416-433`).
- **观察者回调不可恢复**: QEMU `MemoryListener` 与 Cloud Hypervisor `GuestMemoryNotification` 均无错误返回路径, 运行期 VFIO/vhost/KVM 失败直接 `hw_error`/`abort()`/`process::exit(1)` (`qemu/hw/vfio/listener.c:653-660`, `cloud-hypervisor/vmm/src/device_manager.rs:898,908`).
- **QOM 间接引用泄漏**: QEMU 对叶子 `MemoryRegion` 误调 `object_unparent()` 会导致在途 `address_space_map` 持有的 `owner` 引用永久泄漏 (`qemu/docs/devel/memory.rst:168-194`, `qemu/hw/vfio/region.c:300-303`).
- **`File` 后端快照 + Balloon 撞穿 `max_map_count`**: Firecracker 用 `MAP_FIXED` 匿名覆映替换离散丢弃页, ~32K 离散 4 KiB 页即耗尽默认 65530 VMA 上限, 失败因旧映射已被撤销只能 `panic!`, 且丢失 `MADV_HUGEPAGE` (`firecracker/src/vmm/src/vstate/memory.rs:801-858`, `docs/ballooning.md:520-530`).
- **`mprotect(PROT_NONE)` 破坏局部故障隔离**: Firecracker 对未插 `virtio-mem` 槽位靠 `PROT_NONE` 防护, 恶意 guest 指向该地址的描述符会令 VMM SIGSEGV, 且对 vhost-user 无效 (`firecracker/docs/memory-hotplug.md:291-295,340-346`).
- **`MAP_PRIVATE` 文件映射 `PUNCH_HOLE` 破坏共享源**: QEMU `ram_block_discard_shared_range` 对带 fd 的 private 映射仍 `fallocate(PUNCH_HOLE)`, 破坏共享同一文件的其他映射 (`qemu/system/physmem.c:4194-4210`).

### memslot 更新
- **默认全量清 EPT (`KVM_X86_QUIRK_SLOT_ZAP_ALL`)**: 普通 x86 KVM VM 删除或移动任意单个 memslot 默认清空所有地址空间全部 SPTE (`linux/Documentation/virt/kvm/api.rst:8740-8748`, `linux/arch/x86/kvm/mmu/mmu.c:7720-7741`).
- **指令模拟路径误报 MMIO**: KVM x86 模拟器遇 `KVM_MEMSLOT_INVALID` 因历史 ABI 退化为 `KVM_EXIT_MMIO` (`linux/arch/x86/kvm/x86.c:5146-5155`).
- **slot 分配器泄漏与越界 bug**: Cloud Hypervisor 恢复时既不重放也不重置 slot ID 致永久泄漏且未查上限 (`cloud-hypervisor/vmm/src/memory_manager.rs:2346-2352`); Firecracker `next_kvm_slot` 永不回收且仅查 `max_memslots <= next` 漏查 `+ slot_cnt` (`firecracker/src/vmm/src/vstate/vm.rs:448-458`, `pmem/device.rs:141-145`).
- **BAR 重编程部分失败与无法互换**: Cloud Hypervisor `AddressManager::move_bar` 失败未回滚 `allocator`/`mmio_bus` (`cloud-hypervisor/vmm/src/device_manager.rs:843-858`); Firecracker 逐 BAR 移动无法互换两 BAR 地址 (`firecracker/docs/device-passthrough.md:288`).
- **Linux 6.18+ io_bus 注册后的 SRCU 延迟**: `kvm_io_bus_register_dev` 改为 `call_srcu` (`linux/virt/kvm/kvm_main.c:6136`) 后, 紧随其后的 memslot 更新即使零读者也阻塞 2~3 个 jiffies, 量级取决于宿主 `CONFIG_HZ` (`firecracker/src/vmm/src/vstate/vm.rs:234-239` 所述 "数十毫秒" 对应 `HZ=100`); 每次 io_bus 注册与 memslot 更新交错都会多付一次 (见附 2).

### 脏页
- **删除跟踪中 memslot 丢脏页**: QEMU 注释直承 PML 缓冲滞留与收集到删除间的并发写竞态 ("Let's cross the fingers", `qemu/accel/kvm/kvm-all.c:1691-1703`); Linux KVM 删槽直接释放位图 (`linux/virt/kvm/kvm_main.c:1766-1767`).
- **`vm-memory` 读失败误标全切片与性能热点**: `ReadVolatile` 读失败标脏全切片引发 UFFD 快照损坏 (`vm-memory-0.18.0/src/io.rs:227-251`, `firecracker/src/vmm/clippy.toml:9-20`); `AtomicBitmap` 逐 bit `SeqCst` (`vm-memory-0.18.0/src/bitmap/backend/atomic_bitmap.rs:85-95`).
- **内核接口陷阱**: 绝不可用 `KVM_CAP_MANUAL_DIRTY_LOG_PROTECT` v1 (`linux/Documentation/virt/kvm/api.rst:8438-8442`); 非手动 `KVM_GET_DIRTY_LOG` 在 `copy_to_user` 失败时破坏位图 (`linux/virt/kvm/kvm_main.c:2346-2350`); IOMMUFD `GET_DIRTY_BITMAP` 切开脏大页 IOPTE 失败后脏态不可恢复 (`linux/include/uapi/linux/iommufd.h:875-879`).
- **边缘清零与 `mincore` 漏脏**: Firecracker `discard_range` 对 hugetlbfs 边缘裸写零未标脏 (`firecracker/src/vmm/src/vstate/memory.rs:762-793`), 无跟踪时 `mincore` 在开 swap 下漏页 (`vm.rs:871-875`); QEMU `vfio_sync_ram_discard_listener_dirty_bitmap` 存在二级指针传参 bug (`qemu/hw/vfio/listener.c:1187-1189`).

### DMA 与固定
- **Linux mm 不拦截对 `FOLL_PIN` 页的 `madvise`/`punch_hole`**: `madvise` 与 `fallocate` 无条件清 PTE/pagecache 却不释物理页, 造成静默 CPU/DMA 分裂 (`linux/Documentation/core-api/pin_user_pages.rst:207-209`, `linux/mm/madvise.c:896-901`, `linux/mm/truncate.c:170-178`).
- **VMM 侧固定不变量 I7 缺口**: QEMU VFIO+vIOMMU 未监听 `RamDiscardManager` 可被恶意 guest 悬空 pin (`qemu/hw/vfio/listener.c:105-123`); Cloud Hypervisor 未校验 balloon 与 VFIO 互斥 (`cloud-hypervisor/vmm/src/config.rs:3843-3854`), 且 `virtio-mem` unplug 先 `discard` 后 `unmap` 无回滚 (`cloud-hypervisor/virtio-devices/src/mem.rs:516-604`).
- **`VFIO_UPDATE_VADDR` 不安全且被 IOMMUFD 拒弃**: 旧式 VFIO 不校验新 `vaddr` 指向同一物理后备, IOMMUFD 兼容层明确不实现 (`linux/include/uapi/linux/vfio.h:1648-1650`, `linux/drivers/iommu/iommufd/vfio_compat.c:297-306`).
- **大页 + VFIO + private 映射触发 CoW**: Cloud Hypervisor #4805 要求 `hugepages` 强制 `MAP_SHARED` (`cloud-hypervisor/vmm/src/memory_manager.rs:2803-2807`); 且其常规 `file` + `shared=false` + `hugepages=true` 路径存在校验不一致 (见 `memory-survey/cloud-hypervisor.md` 痛点).

### 快照与恢复
- **半重放半重算脆弱性**: Cloud Hypervisor 平台 MMIO/IRQ 重算耦合初始化顺序, `phys_bits` 变动破坏窗口 (`cloud-hypervisor/vmm/src/device_manager.rs:1337-1411`).
- **UFFD / `SharedMemfd` 陷阱**: 外部处理进程崩溃致 VMM 挂死; Linux < 6.4 下 `SharedMemfd` + THP 被 `khugepaged` 清零未填充页; `SharedMemfd` Full 快照实体化空洞页 (`firecracker/docs/snapshotting/shared-memfd.md:248-291`).
- **`vhost-user` `reset()` 失败后外部后端仍可写已释放内存**: (`firecracker/src/vmm/src/devices/virtio/device.rs:254-269` TODO).

### 其他
- **`vm-memory` 契约与实现细节缺陷**: `copy_slice` > 8B 非 volatile (`vm-memory-0.18.0/src/volatile_memory.rs:1402-1420`), `Iotlb` 缺溢出检查与 LRU 淘汰 (`iommu.rs:249-284`), `MmapRegion::new` 文档错写 shared 实为 `MAP_PRIVATE` (`mmap/unix.rs:235-244`), 错误类型过度折叠 (`guest_memory.rs:96-113`), `linux-loader` `PvhBootConfigurator` `checked_offset` 尾字节 off-by-one (`linux-loader-0.14.0/src/configurator/x86_64/pvh.rs:159-168`), 以及 Cloud Hypervisor 多处规避 `vm-memory` #174 部分读写 (`cloud-hypervisor/vmm/src/memory_manager.rs:1211-1231`).
- **Guest 侧内核局限**: Linux `acpi_memhotplug` 无热插回滚 (`linux/drivers/acpi/acpi_memhotplug.c:200-202`), `virtio_mem` 卸载无法回收内存且 `alloc_contig_range` 仅重试 5 次 (`linux/drivers/virtio/virtio_mem.c:1231-1236,3029-3036`), free page hinting 存在规范级数据损坏竞态 (`firecracker/docs/ballooning.md:474-496`), balloon 面对大页易失效或触发分配 (`qemu/hw/virtio/virtio-balloon.c:108-127`, `firecracker/docs/ballooning.md:114-132`), Cloud Hypervisor `virtio-pmem` 热拔泄漏 `mem64_allocator` 地址 (`cloud-hypervisor/vmm/src/device_manager.rs:5749-5827`).

## 5. 对问题清单的补充与修订建议

以下条目均源自各原始报告 "问题清单之外的新发现", 作为 M0 评审提案 (非最终决策):

1. **Q3 / Q10 增补: 统一 sealed `memfd` + IOMMUFD 原生热升级路径** (来源: `memory-survey/linux-specs.md`, `qemu.md`, `firecracker.md`).
   - Linux 7.4 `iommufd` 拒绝 `VFIO_UPDATE_VADDR` 而原生支持 `IOMMU_IOAS_MAP_FILE` + `IOMMU_IOAS_CHANGE_PROCESS`, 与 QEMU 11 CPR-transfer、Cloud Hypervisor `memfds` 及 Firecracker 单一 sealed `MemfdBacking` 高度趋同. 建议在 Q3/Q10 中将 "guest RAM 统一落入 sealed memfd 并以同偏移布局同时服务快照与热升级/IOMMUFD" 作为显式设计选项评审.
2. **Q6 增补: `KVM_X86_QUIRK_SLOT_ZAP_ALL` 与 Linux 6.18+ `irqchip` SRCU 初始化顺序** (来源: `memory-survey/linux-specs.md`, `firecracker.md`).
   - 建议在 Q6 中补充: (a) 动态 memslot 场景下通过 `KVM_CAP_DISABLE_QUIRKS2` 关闭 `SLOT_ZAP_ALL`; (b) 初始 memslot 集中在 io_bus 设备注册 (irqchip, PIT2, ioeventfd) 之前完成, 已在 `KvmVm` 两阶段 typestate 中落实; 在 Intel VMX 与开启 AVIC 的 AMD 上首个 vCPU 仍会付一次 2~3 jiffies, 只有在 `create_irqchip` 与 `create_vcpu(0)` 之间穿插足够耗时的非 KVM 初始化 (如加载内核) 才能在后台消化, AMD 未开 AVIC 与 aarch64 则可完全消除; (c) `KVM_CREATE_VM` 假 `EINTR` 重试与未来 `KVM_PRE_FAULT_MEMORY` 遇 `KVM_MEMSLOT_INVALID` 返 `-EAGAIN` 重试.
3. **Q8 增补: vIOMMU + `virtio-mem` 组合下 I7 的明确语义与多源可共享谓词** (来源: `memory-survey/qemu.md`).
   - QEMU 11 将 `RamDiscardManager` 升级为多源 AND 聚合以同时容纳 `virtio-mem` 与 `guest_memfd`, 同时暴露了 VFIO+vIOMMU+`virtio-mem` 的悬空 pin 漏洞. 建议在 Q8 中显式追问: 有 vIOMMU 时如何阻止或吊销指向 `virtio-mem` 待拔块的 IOVA 映射, 以及是否把区域 "可共享/有效页集" 抽象为可组合谓词以平滑容纳未来 `guest_memfd`.
4. **Q7 增补: `balloon` `PAGE_POISON` 与大页对齐合并, `virtio-mem` `PERSISTENT_SUSPEND`** (来源: `memory-survey/linux-specs.md`, `cloud-hypervisor.md`, `firecracker.md`).
   - 建议在 Q7 补入约束: 协商 `VIRTIO_BALLOON_F_PAGE_POISON` 且 `poison_val != 0` 时不得清零丢页; 宿主页 > 4 KiB 时 balloon 必须排序合并仅丢宿主整页.
5. **Q11 增补: x86-64 架构硬保留区间清单** (来源: `memory-survey/cloud-hypervisor.md`, `linux-specs.md`).
   - 建议在 Q11 固定布局中显式计入 AMD HyperTransport `1012 GiB..1 TiB` 洞、64-bit 顶部 64 KiB 保留以及 Intel KVM 3 页 TSS + 1 页 identity map 保留区.
6. **Q10 增补: 早期状态迁移与 CoW 增量重快照** (来源: `memory-survey/qemu.md`, `cloud-hypervisor.md`, `firecracker.md`).
   - 建议在 Q10 评估: (a) 迁移前先发 `virtio-mem` 位图 (`early_migration`) 以便目的端精准预分配; (b) `validate_layout` 式跨组件反序列化纯函数校验; (c) 未来本地克隆树是否预留 `FICLONE` + `/proc/self/pagemap` CoW 增量重快照.
7. **Q12 / Q4 增补: `vm-memory` 验证隔离与 `linux-loader` 边界陷阱** (来源: `memory-survey/vm-memory.md`, `firecracker.md`).
   - 建议在 Q12 明确纯决策层不依赖 `vm-memory` 类型以扫清 Kani 证明障碍 (参照 `virtio-queue` `verification.rs` 与 Firecracker `DirtyPages` Kani 证明), 并记录 `linux-loader 0.14` `PvhBootConfigurator` `checked_offset` 尾字节 off-by-one 与 `vm-memory` `ReadVolatile` 误标脏两项接入注意事项.
8. **试验台 S3 / S6 / S8 补充关注点** (来源: 综合调研).
   - 建议在 S6 中显式验证 "未 unmap 时 `madvise` 固定页" vs "先 unmap 再 discard" 的行为差异 (响应 Q7/Q8 报告分歧); 在 S4/S8 中顺带观测 `KVM_X86_QUIRK_SLOT_ZAP_ALL` 开关及指令模拟访问 `KVM_MEMSLOT_INVALID` 的行为.

## 附: 引用抽查记录

从 5 份原始报告各抽查 4 处跨节引用 (共 20 处), 全部逐行打开原文核对: **20/20 通过**.

| # | 报告 | 引用位置 | 结果 | 核对摘要 |
| :--- | :--- | :--- | :--- | :--- |
| 1 | `qemu.md` | `qemu/system/memory.c:2505-2512` | 通过 | `subregion->priority >= other->priority` 确认同优先级后插入者排在前面覆盖先插入者. |
| 2 | `qemu.md` | `qemu/accel/kvm/kvm-all.c:1904-1973` | 通过 | `kvm_region_commit` 检测删/加地址重叠后调用 `accel_ioctl_inhibit_begin/end`, 先全删后全加. |
| 3 | `qemu.md` | `qemu/hw/vfio/listener.c:105-123` | 通过 | 原文注释确认 VFIO + vIOMMU + `virtio-mem` 恶意 guest 可悬空 pin 并造成视图不一致, 靠 `RLIMIT_MEMLOCK` 缓解. |
| 4 | `qemu.md` | `qemu/accel/kvm/kvm-all.c:1691-1703` | 通过 | 原文注释确认删跟踪中 slot 忽略 PML 缓冲与收集到删除间写入 ("Let's cross the fingers"). |
| 5 | `cloud-hypervisor.md` | `cloud-hypervisor/vmm/src/memory_manager.rs:2775-2815` | 通过 | `create_ram_region_raw` 确认四类后备分支及 `hugepages` 强制 `MAP_SHARED` 规避 #4805 CoW/VFIO pin. |
| 6 | `cloud-hypervisor.md` | `cloud-hypervisor/vmm/src/memory_manager.rs:2346-2352` | 通过 | 确认恢复时从 `data.next_memory_slot` 初始化计数并将 `free_list` 置空 `Vec::new()`. |
| 7 | `cloud-hypervisor.md` | `cloud-hypervisor/virtio-devices/src/mem.rs:516-559` | 通过 | 确认 unplug 先调 `discard_memory_range` (516 行), 改 `blocks_state` (524 行), 最后 `handler.unmap` (552 行), 出错无回滚. |
| 8 | `cloud-hypervisor.md` | `cloud-hypervisor/vmm/src/lib.rs:1898-1914` | 通过 | 确认 `vm.snapshot()` 后为 Precopy 额外补做一轮 `vm.dirty_log()` + `send_memory_ranges`. |
| 9 | `firecracker.md` | `firecracker/src/vmm/clippy.toml:9-20` | 通过 | 确认 `disallowed-methods` 禁用 4 个 `vm_memory` `ReadVolatile`/`Bytes` 读方法并写明 UFFD 快照损坏原因. |
| 10 | `firecracker.md` | `firecracker/src/vmm/src/vstate/memory.rs:801-858` | 通过 | 确认 `remap_anonymous_range` 用 `MAP_FIXED | MAP_ANONYMOUS | MAP_PRIVATE | MAP_NORESERVE`, 失败 `panic!`, 且含 THP TODO. |
| 11 | `firecracker.md` | `firecracker/src/vmm/src/vstate/vm.rs:448-458` | 通过 | 确认 `next_kvm_slot(slot_cnt)` 仅检查 `max_memslots <= next` 而未检查 `next + slot_cnt`. |
| 12 | `firecracker.md` | `firecracker/src/vmm/src/devices/virtio/mem/persist.rs:38-94` | 通过 | 确认 `VirtioMemState::validate_layout` 纯函数校验对齐、上界与 `region.plugged` 逐位匹配 `plugged_blocks` 归约. |
| 13 | `vm-memory.md` | `vm-memory-0.18.0/src/volatile_memory.rs:1402-1420` | 通过 | 确认 `copy_slice` 仅 `total <= size_of::<usize>()` 调 `copy_slice_volatile`, 否则调 `std::ptr::copy_nonoverlapping`. |
| 14 | `vm-memory.md` | `arc-swap-1.9.3/src/debt/mod.rs:81-114` | 通过 | 确认 `Debt::pay_all` 遍历线程 debt 槽并通过 `T::inc` + `slot.pay` 转移强引用, 写者不等待读者退出. |
| 15 | `vm-memory.md` | `vm-memory-0.18.0/src/iommu.rs:599-602` | 通过 | 确认 `IommuMemory` 用 `self.iova.0 as usize` 切位图并 `replace_bitmap` 覆盖物理位图切片. |
| 16 | `vm-memory.md` | `virtio-queue-0.18.0/src/queue/verification.rs:327-367` | 通过 | 确认 Kani 证明因 `binary_search` 循环与 `check_range` 默认迭代器手写 `SingleRegionGuestMemory` 绕开 `GuestMemoryMmap`. |
| 17 | `linux-specs.md` | `specs-pdf-to-txt/NCB-PCI_Express_Base_7.1.txt:71995-72001` | 通过 | 原文确认 Section 7.7.2 要求非 MSI-X CSR 不得与 MSI-X Table/PBA 共享自然对齐 4 KiB 区间. |
| 18 | `linux-specs.md` | `linux/arch/x86/kvm/x86.c:5145-5189` | 通过 | 原文确认模拟器读/写 guest 内存失败兜底为模拟 MMIO ("historical ABI for decades"). |
| 19 | `linux-specs.md` | `linux/drivers/iommu/iommufd/vfio_compat.c:297-306` | 通过 | 原文确认 `case VFIO_UPDATE_VADDR: return 0;` 及 "It is hard to see how this could be implemented safely." 注释. |
| 20 | `linux-specs.md` | `linux/Documentation/virt/kvm/api.rst:8740-8748` | 通过 | 原文确认 `KVM_X86_QUIRK_SLOT_ZAP_ALL` 默认在删/移 memslot 时使全 VM 所有 SPTE 失效. |

## 附 2: irqchip 与 memslot 顺序的 SRCU 延迟 (2026-12-05 用户研究与实测)

> 本节为 M0 之后的补充研究, 非研究子代理报告内容.

**机制 (为什么零读者也会阻塞)**:
1. `KVM_CREATE_IRQCHIP` 注册 PIC (3 次) 与 IOAPIC (1 次), `KVM_CREATE_PIT2` 注册 PIT (2 次), `KVM_IOEVENTFD` 也走同一注册函数 (`linux/arch/x86/kvm/i8259.c:608-617`, `linux/arch/x86/kvm/ioapic.c:734`, `linux/arch/x86/kvm/i8254.c:774-781`, `linux/virt/kvm/eventfd.c:903`). Linux 6.18 (commit `7d9a0273c459`) 起 `kvm_io_bus_register_dev` 以 `call_srcu` 释放旧 bus (`linux/virt/kvm/kvm_main.c:6136`), 发起的是普通 (非加急) 宽限期 (`linux/kernel/rcu/srcutree.c:1648-1652`).
2. 普通宽限期把 `srcu_gp_seq` 切到 `SRCU_STATE_SCAN1` 后, 以 `SRCU_INTERVAL` (1 jiffy) 延迟调度 `process_srcu`, 叠加 timer wheel 防提前触发的向上取整, 首次扫描前要在定时器上等 1~3 个 jiffies (`linux/kernel/rcu/srcutree.c:693,730-753,1193-1212,2351-2366`, `linux/kernel/time/timer.c:537`).
3. 紧接着的 memslot 更新经 `kvm_swap_active_memslots` 调用 `synchronize_srcu_expedited` (`linux/virt/kvm/kvm_main.c:1660`), 但它只更新 `srcu_gp_seq_needed_exp`, 不会提前唤醒已在定时器上休眠的 `process_srcu` (`linux/kernel/rcu/srcutree.c:1095-1120`; commit `34dc27f02cb3`: "If the current SRCU grace period is already waiting, that wait will complete before the expediting takes effect."). 此后 `kvm->srcu` 回到空闲, 后续 memslot 更新恢复约 10 us.

**本机实测** (Linux `7.0.0-44-generic`, `CONFIG_HZ=1000`, Intel Xeon, 无 vCPU 运行):

| 顺序 | `set_memslot` (slot 0) | `KVM_CREATE_IRQCHIP` | `KVM_CREATE_VCPU(0)` |
| :--- | :--- | :--- | :--- |
| 先 memslot, 后 irqchip | 12.0 us | 10.7 us | - |
| 先 irqchip, 后 memslot | 2884.3 us (分布 1.1~2.9 ms) | 11.4 us | - |
| irqchip, 休眠 3 ms, 再 memslot | 10.8 us | - | - |
| irqchip 后连设 4 个 memslot | slot 0 为 1441 us, slot 1~3 为 11~19 us | - | - |
| memslot, irqchip, vcpu(0) | 13.2 us | 12.4 us | 2846.0 us |
| irqchip, memslot, vcpu(0) | 2860.9 us | 12.9 us | 34.8 us |

**边界条件**:
1. 延迟量级为 2~3 个 jiffies, 取决于宿主 `CONFIG_HZ`: `HZ=1000` 为 2~3 ms, `HZ=250` 为 8~12 ms, `HZ=100` 为 20~30 ms (Firecracker 所述 "数十毫秒").
2. Intel VMX (`linux/arch/x86/kvm/vmx/vmx.c:7586-7590`) 与开启 AVIC 的 AMD (`linux/arch/x86/kvm/svm/avic.c:444-456`) 在创建首个 vCPU 时调用 `kvm_alloc_apic_access_page`, 注册 APIC access page 私有 memslot (`linux/arch/x86/kvm/lapic.c:2910-2928`), 同样触发一次 `synchronize_srcu_expedited`; 而 x86 禁止在 vCPU 创建后再创建 irqchip (`linux/arch/x86/kvm/x86.c:4474-4476`). 因此在这些平台上单纯调序只是把等待从 `set_memslot` 转移到 `create_vcpu(0)`.

**对我们的含义**:
- 集中先注册全部 memslot, 再注册全部 io_bus 设备 (irqchip, PIT2, ioeventfd), 把等待次数压到至多 1 次 (Intel VMX 与 AMD AVIC) 或 0 次 (AMD 未开 AVIC 与 aarch64).
- 在 `create_irqchip` 与 `create_vcpu(0)` 之间安排超过 2~3 个 jiffies 的非 KVM 初始化 (如加载内核镜像), 可在后台消化 Intel 上剩余的这一次.
- 运行期热插 (新增 memslot, 新增 ioeventfd) 每次与 io_bus 注册交错仍会付一次, 这是 S2 / S8 场景应观测的性能项.

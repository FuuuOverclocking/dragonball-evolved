# Cloud Hypervisor 内存设施调研

> 状态: M0 原始调研报告, 由研究子代理生成, 引用未全部人工核对.

## 概览
- 核心类型: `GuestRegion` 封装 `vm_memory::GuestRegionMmap<AtomicBitmap>`(vm-memory 0.18.0, `cloud-hypervisor/Cargo.toml:108`), 可选 `AlignedMapping` 与 KVM memslot 生命周期(Drop 时自动注销 memslot 并归还 slot ID, `cloud-hypervisor/vm-allocator/src/guest_memory.rs:56-69,388-441`); `GuestMemory` 包装 `GuestMemoryAtomic<GuestRegionCollection<GuestRegion>>` 与 `Vec<Weak<dyn GuestMemoryNotification>>`(`cloud-hypervisor/vm-allocator/src/guest_memory.rs:454-460`).
- 所有权结构: `MemoryManager` 持有 `guest_memory: GuestMemory`, `memory_zones: HashMap<String, MemoryZone>`, `guest_ram_regions: Vec<GuestRamRegion>`, `ram_allocator: AddressAllocator`, `memory_slot_allocator: Arc<MemorySlotAllocator>`, `allocator: Arc<Mutex<SystemAllocator>>`(`cloud-hypervisor/vmm/src/memory_manager.rs:456-495`); 设备侧主机后备区域(virtio-pmem, VFIO BAR, ivshmem, virtio SHM)由各设备自行持有 `GuestRegion`, 不进入 `guest_memory`(`cloud-hypervisor/virtio-devices/src/pmem.rs:268`, `cloud-hypervisor/pci/src/vfio.rs:346`, `cloud-hypervisor/vmm/src/device_manager.rs:5293`).
- 数据流: `MemoryManager` 构造阶段先建 mmap 与 `GuestMemory`, 随后在 `Vm::hypervisor_specific_init` 调 `allocate_address_space()` 注册全部 RAM memslot(`cloud-hypervisor/vmm/src/vm.rs:872-876`); virtio 设备在 `activate(ActivationContext { mem: GuestMemory, ... })` 获得 `GuestMemory` 克隆, 每次处理请求通过 `.memory()` 取 `GuestMemoryLoadGuard`(`cloud-hypervisor/virtio-devices/src/device.rs:65-71`); 外部 DMA/vhost-user 消费者注册 `Weak<dyn GuestMemoryNotification>` 接收区段增删通知(`cloud-hypervisor/vm-allocator/src/guest_memory.rs:472-518`).

## Q3 后备与所有权
- 做法:
  - 后备四分法(`create_ram_region_raw`, `cloud-hypervisor/vmm/src/memory_manager.rs:2775-2815`):
    1. 本地迁移传入 `existing_memory_file`: 强制 `MAP_SHARED` 复用原 fd;
    2. 指定 `zone.file` 路径: `open_backing_file` 打开已有文件(拒绝目录), 按 `zone.shared` 选 `MAP_SHARED`(读写打开)或 `MAP_PRIVATE`(只读打开);
    3. `shared || hugepages` 且无文件: `memfd_create("ch_ram", MFD_CLOEXEC | MFD_ALLOW_SEALING | [MFD_HUGETLB | log2(size)<<26])`, `set_len` 后加 `F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_SEAL` 防止外部进程 truncate 触发 VMM `SIGBUS`, 强制 `MAP_SHARED`(`hugepages` 也强制 `MAP_SHARED` 以规避 VFIO pin 触发 CoW 的 #4805 问题);
    4. 其余默认: `MAP_PRIVATE | MAP_ANONYMOUS`.
  - 附加属性: `reserve` 默认等于 `hugepages`, 关闭时加 `MAP_NORESERVE`; `host_numa_node` 用 `mbind(MPOL_BIND, MPOL_MF_STRICT | MPOL_MF_MOVE)` 绑定(禁止与 `shared=on` + 常规文件混用); `thp && !hugepages` 加 `MADV_HUGEPAGE`; `GuestRegion::register` 统一加 `MADV_DONTDUMP`, `mergeable` 加 `MADV_MERGEABLE`(配置校验禁止 `shared && mergeable`); `prefault` 用 `MADV_POPULATE_WRITE`; 机密计算(SEV-SNP)另按 slot 分配 `guest_memfd`(`KVM_MEM_GUEST_MEMFD`).
  - 后备与 GPA 放置关系: 支持一对多映射同一文件不同偏移(`create_memory_regions_from_zones` 跨越 3G-4G MMIO 空洞或 1012G-1TiB AMD HT 空洞时, 用递增 `file_offset` 对同一 zone 文件做多次 mmap); `virtio-mem` 则是单个大后备(始终匿名或 memfd, 忽略 `zone.file`, 按 `hotplug_size` 整体 mmap + 单一 KVM memslot)再按 2MiB 块由 `BlocksState` 位图逻辑暴露.
  - 设备侧后备: `virtio-pmem` 映射独立文件(`MAP_SHARED` 或 `discard_writes` 时 `MAP_PRIVATE`)由 `Pmem._mapping` 独占; VFIO BAR 用 `AlignedMapping::mmap` + `GuestRegion::from_file` 按稀疏段克隆设备 fd 映射; `ivshmem` 复用 `create_ram_region_raw` 映射共享文件.
  - 谁要求 fd 后备: `vhost-user`(disk/net/fs/generic), `vfio-user` 与本地热升级 `memory_mode=memfds` 均校验 `VmConfig::backed_by_shared_memory()`(`shared || hugepages`), 且 vhost-user `memory_region_info()` 与 `MemoryManager::memory_slot_fds()` 都要求 `region.file_offset().is_some()`.
- 证据:
  - `cloud-hypervisor/vmm/src/memory_manager.rs:881-1022,1109-1115,2136-2142,2456-2487,2700-2866,3368-3376`
  - `cloud-hypervisor/vm-allocator/src/guest_memory.rs:56-69,113-157,186-222`
  - `cloud-hypervisor/vm-allocator/src/aligned_mapping.rs:94-182`
  - `cloud-hypervisor/hypervisor/src/kvm/mod.rs:941-980`
  - `cloud-hypervisor/vmm/src/config.rs:3433-3448,3674-3725,3802-3823`
  - `cloud-hypervisor/vmm/src/lib.rs:3456-3462`
  - `cloud-hypervisor/virtio-devices/src/vhost_user/vu_common_ctrl.rs:141-152`
  - `cloud-hypervisor/vmm/src/device_manager.rs:3680-3715,5266-5293`
  - `cloud-hypervisor/pci/src/vfio.rs:2851-2874`
- 对我们的含义:
  - 热升级(`memfds`)与 vhost-user 都天然要求 RAM 后备具备 fd 且 `MAP_SHARED`, 我们的模型把"后备对象(含 fd/offset)"与"GPA 放置"解耦是一对多与 `virtio-mem` 共享的最小抽象.
  - `memfd` 加 `F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_SEAL` 是面向不可信外部进程(vhost-user)防 `SIGBUS` 的必须实践; `hugepages` 强制 `MAP_SHARED` 规避 VFIO pin CoW 值得纳入约束.

## Q5 视图发布与回收 (并发协议)
- 做法:
  - 视图发布: `GuestMemory` 内部持 `GuestMemoryAtomic<GuestRegionCollection<GuestRegion>>`(底层 `ArcSwap` + `Mutex` 串行写). 持有者包括 `MemoryManager`, `VmOpsHandler`(vCPU 访问), 所有已激活 virtio 设备及其 epoll worker(通过 `ActivationContext.mem`), `VfioPciDevice`, `VfioUserDmaMapping`, `VdpaDmaMapping`, `VhostUserCommon`.
  - 热插发布协议(`add_region`): 在 `notifiers` 锁与 `regions` 写锁内, 先用 `insert_region(Arc::clone(region))` 构造新 `GuestRegionCollection` 并原子 `replace()`, 再同步遍历所有存活的 `Weak<dyn GuestMemoryNotification>` 回调 `region_added(region)`(VFIO/vDPA/vfio-user 执行 DMA map, vhost-user 发 `ADD_MEM_REG` 或 `SET_MEM_TABLE`). ACPI 热插顺序为: `create_ram_region` -> `region.register()`(KVM memslot) -> `guest_memory.add_region()`(更新 `GuestMemoryAtomic` + 通知全部外部消费者) -> 更新 `hotplug_slots` -> `notify_hotplug`(ACPI GED 中断告知 guest).
  - 回收与"是否会在使用中 munmap":
    - 对 RAM 区域: 虽然 `GuestMemory::remove_region` 已实现(原子替换集合后回调 `region_removed`), 但在整个非测试代码中 **没有任何生产调用点**(经全局搜索确认, 仅定义于 `vm-allocator/src/guest_memory.rs:499`). ACPI 内存移除未实现(`EJECT_FLAG` 仅打印 warn), `virtio-mem` 与 `balloon` 只对已保留的虚拟地址区间做页丢弃(`fallocate`/`madvise`), 不移出 `GuestMemory`, 不 `munmap`.
    - 对旧 `GuestRegionCollection` 快照: worker 通过 `mem.memory()` 获取 `GuestMemoryLoadGuard`(持有 `Arc<GuestRegionCollection<GuestRegion>>`), 即使发生 `add_region`/`remove_region`, 只要仍有 guard 或 `Arc<GuestRegion>` 存活, `GuestRegion::drop`(注销 KVM memslot + `munmap`)就不会触发; 因此对 RAM 走的是 `Arc` 引用计数保活 + 实际上永不移除的混合形态.
    - 唯一运行时变更/卸载 `GuestRegion` 的路径是设备 BAR/PMEM: (1) PCI BAR 重编程调用 `GuestRegion::move_guest_address`, 先 `remove_user_memory_region` 再 `create_user_memory_region`, 期间不暂停 vCPU, 依赖 KVM SRCU, 但不 `munmap` 宿主映射; (2) PCI 设备热拔(`eject_device`)先移除 bus/停止 worker 再 drop 设备对象, 触发 `GuestRegion::drop` 注销 memslot 与 `munmap`(不经过 `GuestMemory`, 因为 BAR/PMEM 不在 `GuestMemory` 中).
    - vhost-user 同步点: 若不支持 `REPLY_ACK`, `update_memory_region` 在移除区域后额外调用 `get_features()` 作为同步屏障, 确保后端处理完毕.
- 证据:
  - `cloud-hypervisor/vm-allocator/src/guest_memory.rs:278-321,388-441,445-518,554-561`
  - `cloud-hypervisor/vmm/src/memory_manager.rs:835-838,2977-3110`
  - `cloud-hypervisor/vmm/src/vm.rs:586-595,2073-2092`
  - `cloud-hypervisor/virtio-devices/src/vhost_user/vu_common_ctrl.rs:154-196`
  - `cloud-hypervisor/virtio-devices/src/vhost_user/mod.rs:538-578,660-671`
  - `cloud-hypervisor/vmm/src/device_manager.rs:893-911,4631-4632,5089,5577-5839`
  - `cloud-hypervisor/virtio-devices/src/vdpa.rs:658-676`
  - `cloud-hypervisor/pci/src/vfio_user.rs:516-538`
- 对我们的含义:
  - Cloud Hypervisor 的实际运行模型印证: RAM 从不动态 `munmap`, `virtio-mem`/`balloon` 靠预留 VMA + 页丢弃实现收缩, 仅新增区段需要 `ArcSwap` 发布.
  - 其 `GuestMemoryNotification` 回调里无法向调用者返回错误(签名为 `fn region_added(&self, &GuestRegion)`), 导致 VFIO/vDPA/vfio-user/vhost-user 一旦通知失败全部直接 `process::exit(1)`(`vmm/src/device_manager.rs:898,908`, `virtio-devices/src/vdpa.rs:666,673`, `pci/src/vfio_user.rs:525,535`, `virtio-devices/src/vhost_user/mod.rs:564`), 违背局部故障隔离原则. 我们的协议层应采用显式两阶段/可返回错误的提交或预留模型, 避免不可恢复的 observer 回调.

## Q6 KVM memslot 策略
- 做法:
  - 区域到 memslot 映射: 每个 `GuestRegion` 独占一个 memslot(`GuestRegion::from_mmap` 分配 `slot`, `register()` 调 `KVM_SET_USER_MEMORY_REGION2`, `Drop` 时以 `memory_size = 0` 删除并归还 slot).
    - 启动 RAM: 按 zone 与 arch RAM 空洞切分, 每段一个 slot.
    - `virtio-mem`: 整个 `hotplug_size` 启动时注册为 **单个** KVM memslot, 不按 2MiB 块拆分(`vmm/src/memory_manager.rs:2251-2269,2456-2487`).
    - ACPI 热插: 每次 `hotplug_ram_region` 新增一个独立 memslot(最多 `HOTPLUG_COUNT = 8` 个).
    - 设备宿主后备区域: `virtio-pmem` 1 个 slot; `ivshmem` 1 个 slot; VFIO BAR 按 `generate_sparse_areas`(剔除 MSI-X table/PBA 页与 NVIDIA BAR0 config mirror)拆成多个 `GuestRegion`, 每段一个 slot.
  - slot 上限检查: 代码中 **未找到** 对 `KVM_CAP_NR_MEMSLOTS` 的查询或校验.
  - 原子替换 vs delete+create: KVM `move_guest_address` 采用先 `memory_size = 0` 删除旧 slot 再以同 slot ID 创建新 GPA 映射的顺序(不暂停 vCPU), 且对 `MemoryVisibility::Private`(SEV-SNP `guest_memfd`)显式禁止移动(`Error::MovePrivateRegion`).
  - 脏页日志与对齐: 通过 `KVM_SET_USER_MEMORY_REGION2` 切换 `KVM_MEM_LOG_DIRTY_PAGES` 标志(按 slot 启停, 禁止 `readonly` 或 `guest_memfd` 槽位); 内存区段大小按 `memory_zone_get_align_size`(普页或 hugetlbfs `statfs.f_bsize` / `hugepage_size`)对齐; VFIO BAR 子页(如 aarch64 64K 页上的 16K NVMe BAR)仅在 offset 0 处扩展至页大小, 非 0 偏移拒绝.
  - slot ID 分配与恢复: `MemorySlotAllocator` 用 `next_memory_slot: AtomicU32` + `memory_slot_free_list: Mutex<Vec<u32>>`(后进先出复用). 快照记录了 `next_memory_slot` 和各区段 `GuestRamRegionState.slot`, **但恢复时没有重放 `state.slot` 也没有恢复 free_list**: `MemoryManager::new` 从 `data.next_memory_slot` 启动递增计数器, `restore_memory_regions_and_zones` 仅用 `state.slot` 去查 `existing_memory_files`, 实际创建区段时重新调 `next_memory_slot()`, 导致每次恢复/热升级都把旧 slot 编号永久泄漏.
- 证据:
  - `cloud-hypervisor/vm-allocator/src/memory_slot.rs:10-39`
  - `cloud-hypervisor/vm-allocator/src/guest_memory.rs:84-109,160-184,278-321,388-441`
  - `cloud-hypervisor/hypervisor/src/kvm/mod.rs:473-492,923-1070`
  - `cloud-hypervisor/vmm/src/memory_manager.rs:398,724-753,1106-1130,2241-2270,2346-2352,2456-2487,3353`
  - `cloud-hypervisor/pci/src/vfio.rs:2640-2874`
- 对我们的含义:
  - 单 slot + 页丢弃对 `virtio-mem` 极省 memslot(避免了按块拆 slot 触及 `KVM_CAP_NR_MEMSLOTS`), 但代价是未插入块在 KVM 侧无 EPT 隔离(guest 越界访问会零页分配). 我们的设计需在"单 slot 省配额"与"按块/动态 slot 强隔离"之间做显式权衡(对应试验台 S8).
  - Cloud Hypervisor 恢复时 slot ID 既不重放又不重置的泄漏 bug 直接证明: slot ID 应当用显式 `IdLedger` 按记录精确重放(支持 H4), 并且外壳应显式校验 `KVM_CAP_NR_MEMSLOTS`.

## Q7 动态变化的种类与语义
- 做法:
  1. **启动布局**: 宿主在 `MemoryManager::new` + `allocate_address_space` 发起; 无 guest 握手; 建立 `GuestMemory`、KVM memslot、`ram_allocator`, 随后由 `DeviceManager` 建立初始 DMA 映射与 vhost-user `SET_MEM_TABLE`; 失败直接中止 VM 创建.
  2. **ACPI DIMM 热插 (已弃用)**: 宿主 via `vm_resize` 发起(仅支持扩容, 缩容仅改配置待重启生效; 禁止在 UFFD restoring 期间和自定义 zone 模式下使用); 顺序: 校验槽位(<=8)/128MiB 对齐/容量/保留区 -> `add_ram_region`(mmap -> KVM `register` -> `GuestMemory::add_region` 同步触发 VFIO/vDPA/vfio-user/vhost-user 映射) -> `ram_allocator.allocate` -> 更新 `HotPlugState{active, inserting, base, length}` -> ACPI GED `MEMORY_DEVICES_CHANGED` 中断; guest 通过 `_SB_.MHPC` AML(`MSCN`/`MSTA`/`MCRS`)读出范围并回写 `MINS` 位确认. guest 可能永不响应(未开启 `auto_online_blocks` 或无 ACPI 驱动), VMM 不阻塞等待; 若 `add_ram_region` 后 `ram_allocator` 或 GED 通知失败, **无回滚**(`GuestMemory`/KVM/VFIO 已提交). 仅支持新增, 故与 VFIO 无回收冲突(新增时自动 DMA map).
  3. **virtio-mem 块插拔**: 宿主 via `resize`/`resize_zone` 发起, 更新 `VirtioMemConfig.requested_size` 并触发 virtio config 中断; 实际块级操作由 guest 驱动发 `PLUG`/`UNPLUG`/`UNPLUG_ALL`/`STATE` virtqueue 请求完成(块大小固定 2MiB, 区域 128MiB 对齐), guest 可能永不响应或只部分拔出(如内存仍被占用).
     - 改变视图: **不改变** `GuestMemory` 和 KVM memslot(启动时已单 slot 全量注册); 改变 `BlocksState` 位图, 宿主物理页(`UNPLUG`/`UNPLUG_ALL` 调 `discard_memory_range`: 有 `host_fd` 则 `fallocate64(PUNCH_HOLE|KEEP_SIZE)`, 非 hugepages 则再调 `madvise(MADV_DONTNEED)`), 以及通过 `dma_mapping_handlers`(`BTreeMap<VirtioMemMappingSource, Weak<dyn ExternalDmaMapping>>`, 覆盖 VFIO Container, vfio-user, vDPA)按块同步 `map`/`unmap`. 启动 `activate()` 时对初始未插块执行一次 `discard_memory_range`.
     - 顺序与回滚缺陷: `UNPLUG` 与 `UNPLUG_ALL` 中 **先执行 `discard_memory_range` 再执行 `handler.unmap`**(`virtio-devices/src/mem.rs:516-559,566-594`), 与固定页面语义相悖(推断: 若页面已被 VFIO pin, 先 `MADV_DONTNEED`/`PUNCH_HOLE` 再 unmap 可能导致钉住页无法回收或宿主页表与 IOMMU 视图短暂脱节); 且 `PLUG`/`UNPLUG` 循环多块或多 handler 失败时直接返回 `VIRTIO_MEM_RESP_ERROR`, **不回滚** 已改写的 `blocks_state` 和已完成的 DMA map/unmap, 造成状态撕裂.
     - 与 VFIO 交互: 无 vIOMMU 时 VFIO 跳过 `virtio_mem_zone` 的静态全量映射, 改注册 `VirtioMemMappingSource::Container` 按已插块逐块 map/unmap(按 2MiB 粒度); 因此支持与 VFIO 共存.
  4. **balloon 充放与 free page reporting**: 宿主 via `resize` 改 `config.num_pages` 并发 config 中断(inflate/deflate), 或由 guest 自主发 `reporting_queue` 请求; guest 可能永不响应.
     - 改变视图: 不改变 `GuestMemory`/KVM memslot/DMA 映射, 仅释放宿主物理页.
     - 回收机制: inflate 按每批 256 个 4KiB PFN 排序去重并合并连续段, 仅丢弃被完整覆盖的 **宿主整页**(兼容 64K 宿主页); `release_memory_range` 对 `MAP_SHARED` 文件后备调 `fallocate64(PUNCH_HOLE|KEEP_SIZE)`, 其余(匿名或 `MAP_PRIVATE` 文件含 CoW 快照)调 `madvise(MADV_DONTNEED)`; `DEFLATE_QUEUE` 是空操作; `reporting_queue` 校验写描述符页对齐后直接调 `release_memory_range`. 单个区间失败仅打 warn, 仍将描述符标记 used.
     - 与 VFIO/固定内存冲突: **代码中未找到任何阻止 balloon 与 VFIO/vDPA/hugepages 共存的校验**(`vmm/src/config.rs:2170-2172,3843-3854` 仅校验 `balloon.size < ram_size`), 属于显著不变量(I7)缺口.
  5. **virtio-pmem**: 宿主在启动或热插(`add_pmem`)发起, 属可热拔 PCI 设备(`is_removable() == true`); 从 `pci_segment.mem64_allocator` 分配 2MiB 对齐 GPA, 独立建 `GuestRegion` 注册 KVM memslot(不进 `GuestMemory`, 故不在 VFIO 全量 RAM 映射或 vhost-user mem table 中); 卸载经 ACPI PCI eject(`remove_device` 设 `pci_devices_down` -> guest `_EJ0` 触发 `eject_device`)等待 guest, drop `Pmem` 时自动注销 memslot, 但 **遗漏归还 `mem64_allocator` 地址区间**.
  6. **宿主后备 BAR (VFIO BAR / virtio SHM BAR / ivshmem)**:
     - 映射与解除: 设备创建时由 `allocate_pci_bars` 分配地址, VFIO `map_mmio_regions` 剔除 MSI-X/quirk 洞后逐段建 `GuestRegion` 注册 KVM memslot(可选 iommufd `dma-buf` P2P DMA 映射); 热拔需 guest `_EJ0` 确认, `VfioPciDevice::drop` 先 `unmap_p2p`(失败则 `process::exit(1)`)再 drop `GuestRegion` 注销 memslot.
     - 运行时重映射: guest 写 PCI BAR 配置空间且 Memory/IO Space Enable 置位时触发 `PciBus::apply_bar_reprogramming` -> `AddressManager::move_bar`(持 allocator 锁移动范围 -> `mmio_bus.update_range` -> `pci_dev.move_bar` 调 `GuestRegion::move_guest_address` 及 P2P unmap/remap -> 更新 `device_tree`). 失败时 `VfioCommon::move_bar` 尝试逐段回滚(回滚失败则 `process::exit(1)`), `PciBus` 调 `restore_bar_addr` 恢复配置空间; 但 `AddressManager::move_bar` 未回滚已移动的 `allocator` 与 `mmio_bus`.
- 证据:
  - ACPI: `cloud-hypervisor/vmm/src/memory_manager.rs:2188-2192,3029-3110,3458-3798`, `cloud-hypervisor/vmm/src/vm.rs:2073-2109`, `cloud-hypervisor/docs/hotplug.md:66-117`
  - virtio-mem: `cloud-hypervisor/virtio-devices/src/mem.rs:425-605,842-911,977-990`, `cloud-hypervisor/vmm/src/device_manager.rs:4619-4642`
  - balloon: `cloud-hypervisor/virtio-devices/src/balloon.rs:285-493,592-636,857-863`, `cloud-hypervisor/vmm/src/config.rs:2170-2172,3843-3854`
  - pmem: `cloud-hypervisor/vmm/src/device_manager.rs:3652-3733,5577-5839`, `cloud-hypervisor/virtio-devices/src/pmem.rs:268,432-434`
  - BAR: `cloud-hypervisor/pci/src/configuration.rs:1116-1327`, `cloud-hypervisor/pci/src/bus.rs:255-274`, `cloud-hypervisor/vmm/src/device_manager.rs:767-860,5261-5294`, `cloud-hypervisor/pci/src/vfio.rs:943-1030,2748-2977`, `cloud-hypervisor/virtio-devices/src/transport/pci_device.rs:1149-1226`
- 对我们的含义:
  - `virtio-mem` 拔出必须严格遵守 "先 DMA unmap -> 再页丢弃 -> 再更新状态/ACK", 且失败回滚要保持原子或可重试(返 `BUSY`/保留状态), 不可盲目改状态.
  - 必须在纯决策层把 `balloon` 与静态固定内存(VFIO/vDPA)设为静态互斥(强制满足 I7).
  - ACPI 内存热插已被 Cloud Hypervisor 明确弃用, 但若我们支持它, 需做好失败回滚而非半提交.

## Q9 脏页跟踪
- 做法:
  - 四个来源取并集:
    1. **KVM dirty log**: `GuestRegion::start_dirty_log` 调 `KVM_SET_USER_MEMORY_REGION2` 置 `KVM_MEM_LOG_DIRTY_PAGES`, `MemoryManager::dirty_log` 调 `KVM_GET_DIRTY_LOG`(按 slot 获取并由 KVM 清零, 页粒度为宿主页大小).
    2. **VMM 用户态设备写入**: 每个 `GuestRegion` 内嵌 `vm_memory::bitmap::AtomicBitmap`. 通过 `vm-memory` `Bytes::write_*`/`read_volatile_from` 写入会自动置位; 绕过 `Bytes` 的系统调用(`readv` 网卡收包 `net_util/src/queue_pair.rs:432-446`, 异步块 I/O 读盘 `block/src/io/request.rs:544-561`)必须手动调用 `slice.bitmap().mark_dirty(0, len)`. `MemoryManager::dirty_log` 调 `region.bitmap().get_and_reset()` 后与 KVM 位图逐 word 按位 OR.
    3. **vhost-user dirty log**: `VhostUserHandle::start_dirty_log` 分配并密封一个覆盖 `[0, last_ram_addr]`(固定 4KiB 粒度)的共享 `memfd`, 发 `SET_LOG_BASE` + `VHOST_F_LOG_ALL` + `VHOST_VRING_F_LOG`(带 `used_guest_addr`). 每次 `dirty_log()` 换发一个新的 `memfd` 令后端切换, 再用 `as_volatile_slice().copy_to` 读取旧 `memfd`(防恶意后端并发写触发 UB)转成 `MemoryRangeTable`.
    4. **VFIO 设备 DMA 脏页**: 支持 VFIO migration v2 + DMA logging 的变体驱动(无 vIOMMU, IOVA=GPA), `VfioPciDevice::start_dirty_log` 对 `self.memory` 全部区段调用内核 `start_dma_logging` 并记录协商页粒度, `dirty_log` 逐段拉取合并(若启用 vIOMMU 则在迁移开始时拒绝).
  - 组合方式与完整性边界:
    - `Vm::dirty_log` 收集 `MemoryManager::dirty_log` + `DeviceManager::dirty_log`(遍历 `device_tree` 中所有 `Migratable` 设备)拼接为 `MemoryRangeTable`; `do_memory_migration` 停机后执行 `remaining.merge(final_dirty_log)` 去重合并.
    - 开启边界: `start_dirty_log()` 在第 0 轮全量拷贝(`MemoryRangePolicy::Sparse`, 跳过 `virtio-mem` 未插块与共享文件空洞) **之前** 执行, 保证全量传输期间的所有并发写入都会进入第 1 轮脏页; `start_dirty_log()` 同时 `reset()` `AtomicBitmap`.
    - 停机与快照副作用边界: 停机(`vm.pause()`)发完最终脏页后, `vm.snapshot()` 仍可能产生内存写入(如 vhost-user 停 vring 排干 in-flight I/O, `VhostUserCommon::snapshot` 在关闭 socket 前把最后一次 `dirty_log()` 缓存在 `saved_dirty_log`), 因此 `send_migration` 在 `vm.snapshot()` **之后** 额外补做一轮 `vm.dirty_log()` + `send_memory_ranges`(`vmm/src/lib.rs:1898-1914`), 直到收到 `Complete` ACK 后才 `stop_dirty_log()`.
  - 迁移期间冻结布局调整的强制层:
    - 控制面在 VMM 外壳通过 **Rust 所有权转移** 强制冻结: `Vmm.vm` 为 `enum VmOwnership { Owned(Vm), Migration { ... }, None }`(`vmm/src/lib.rs:681-695`). 启动迁移时 `Vm` 被 move 进迁移工作线程, 控制面所有 `vm_resize`/`vm_resize_zone`/`vm_add_*`/`vm_remove_device` 均匹配 `VmOwnership::Migration` 直接返回 `VmError::VmMigrating`.
    - 推断: guest 侧发起的动作(如 `virtio-mem` 响应先前请求插拔块、PCI BAR 重编程)在 precopy vCPU 运行期间并未被设备层显式冻结; `virtio-mem` 第 0 轮按 `plugged_ranges` 发送, 若 precopy 期间 guest 新插块且未写入零页则无需发送, 若写入则会进 KVM 脏页; 但若 guest 在 precopy 期间移动了 BAR 或改变了 VFIO 跟踪区段, 存在潜在竞态.
- 证据:
  - `cloud-hypervisor/vm-allocator/src/guest_memory.rs:231-262`
  - `cloud-hypervisor/vmm/src/memory_manager.rs:3984-4051`
  - `cloud-hypervisor/hypervisor/src/kvm/mod.rs:473-492,1302-1331`
  - `cloud-hypervisor/net_util/src/queue_pair.rs:432-446`, `cloud-hypervisor/block/src/io/request.rs:544-561`
  - `cloud-hypervisor/virtio-devices/src/vhost_user/vu_common_ctrl.rs:932-1073`
  - `cloud-hypervisor/virtio-devices/src/vhost_user/mod.rs:908-996`
  - `cloud-hypervisor/pci/src/vfio.rs:2406-2458,2983-2995,3223-3235`
  - `cloud-hypervisor/vmm/src/vm.rs:3083-3098`, `cloud-hypervisor/vmm/src/device_manager.rs:6516-6542`
  - `cloud-hypervisor/vmm/src/lib.rs:681-695,1552-1557,1698-1732,1898-1960,2918-2923,2969-2976`
  - `cloud-hypervisor/vm-migration/src/protocol.rs:449-492,540-557`
- 对我们的含义:
  - 用所有权转移(`VmOwnership::Migration`)把"迁移期间禁止控制面变更布局"编码进类型系统, 与我们的 Typestate/所有权品味高度契合; 同时我们还应在设备协议层明确 guest 侧布局变更(如 BAR 重编程 / virtio-mem)在迁移中的约束.
  - "先开 dirty log -> 全量发送 -> 停机 -> 最终脏页 -> snapshot(排干外部后端) -> 再补一轮脏页 -> Complete -> 关 dirty log" 是防止停机收尾漏脏的关键序列(满足 I5); 且手动 `mark_dirty` 极易遗漏(例如每新增一条 `readv`/`io_uring` 路径都需人工维护), 我们应考虑在访问层尽量收窄绕过点或用类型强制标记.

## Q10 快照, 迁移与热升级
- 做法:
  - 本地快照目录包含三个文件(`vmm/src/vm.rs:3016-3079`, `docs/snapshot_restore.md:41-61`):
    1. `config.json`: `VmConfig` 序列化(JSON, 允许恢复前少量编辑);
    2. `state.json`: `Snapshot` 树(JSON), 含 `VmSnapshot`、`CpuManager`、`MemoryManagerSnapshotData`、`DeviceManagerState`(含 `DeviceTree` 与各设备子快照, 含 `MemState.blocks_state`、`BalloonState`、`IommuState` 等). 其中 `MemoryManagerSnapshotData` 持久化: `memory_ranges: MemoryRangeTable`(记录写入 `memory-ranges` 文件的精确 GPA 范围)、`guest_ram_region_states: Vec<GuestRamRegionState>`(slot/gpa/size/zone_id/virtio_mem/file_offset)、`start_of_device_area`、`boot_ram`、`current_ram`、`arch_mem_regions`、`hotplug_slots`、`next_memory_slot`、`selected_slot`、`next_hotplug_slot`.
    3. `memory-ranges`: 按 `snapshot_memory_ranges` 顺序拼接的 RAM 原始字节流.
  - 持久化内容与稀疏/零页优化:
    - `MemoryManager::snapshot()` 使用 `MemoryRangePolicy::SkipPersisted`: 跳过 `virtio-mem` 未插块(只取 `plugged_ranges()`), 并跳过 `MAP_SHARED` 且硬链接计数 `st_nlink > 0` 的常规后备文件(认为已在磁盘持久化); 匿名内存、私有文件、`memfd`(`st_nlink == 0`)仍写入 `memory-ranges`.
    - 写入优化(`Transportable::send`): 若由 CoW 快照恢复且范围未变, 优先用 `FICLONE`(`clone_file_range`)克隆源快照文件, 再读 `/proc/self/pagemap` 仅覆写私有脏页(`write_private_pages`); 否则对 `MAP_SHARED` fd 用 `lseek(SEEK_DATA/SEEK_HOLE)` 稀疏拷贝(`write_region_sparse`), 匿名/hugetlbfs 退化为全量流式写入(`write_guest_range`, 带 vm-memory#174 部分写循环规避).
  - 四种快照恢复模式(`MemoryRestoreMode`):
    - `Copy`: 用 `SEEK_DATA/SEEK_HOLE` 跳过空洞把 `memory-ranges` 读入新映射(带 vm-memory#174 部分读循环);
    - `CopyOnWrite`: 在注册任何 KVM memslot 之前, 对纯匿名私有 RAM 用 `mmap(MAP_PRIVATE | MAP_FIXED)` 直接把快照文件叠映上去, 并在不支持的配置(shared/hugepages/VFIO/vDPA/vfio-user/hotplug/KSM/NUMA/reserve/pvmemcontrol)自动回退到 `Copy`;
    - `OnDemand` / `OnDemandNoBackgroundFetchPages`: 注册 `userfaultfd` 按需 `UFFDIO_COPY`(稀疏空洞预先在 `served` 位图置位跳过), 可选后台线程预取, 支持 vhost-user `PAGEFAULT` 协议(借助 `UffdRegistry` + `MINOR` 模式处理共享页), 源故障时对未恢复页执行 `UFFDIO_POISON`.
  - 本地热升级(`memory_mode=memfds` over Unix socket):
    - 协议序列(`vm-migration/src/protocol.rs:55-74`, `vmm/src/lib.rs:1084-1166,1758-1977`): `Start`(版本协商) -> 逐槽位 `Command::MemoryFd`(经 Unix `SCM_RIGHTS` 传 `(slot: u32, fd)`) -> `Command::Config`(传 `VmMigrationConfig`, 内含 `VmConfig` + `common_cpuid` + `MemoryManagerSnapshotData` + `memory_mode`, 接收端此时就 `MemoryManager::new` 把收到的 fd 按 `state.slot` 映射进内存但不注册 memslot) -> 源端暂停 VM + 释放磁盘锁 + `vm.snapshot()` -> `Command::State`(传 `Snapshot` 树, 接收端 `restore_state` 更新 ACPI 槽状态并重建 `Vm` + 注册 memslot + 恢复设备与 vCPU) -> `Command::Complete`/`CompletePaused`(接收端 `resume()`). 可选 `preserve_source=on` 保留暂停态源端.
  - 跨机活迁移额外支持 `Precopy`(多 TCP 连接并行传 `MemoryRangeTable` + 字节流)与实验性 `Postcopy`(目的端用 UFFD 通过独立 `Fault` 连接发 `Command::PageFault` 按需拉页).
  - 严格恢复顺序(`vmm/src/lib.rs:1300-1532,2098-2172`, `vmm/src/vm.rs:871-917,1024-1056,1367-1416,2567-2607`):
    1. 校验 CPUID 兼容性与配置;
    2. `MemoryManager::new_from_snapshot` / `MemoryManager::new(..., restore_data, existing_memory_files)`: 重建所有 `GuestRegion` mmap(此时尚未调 KVM `register`), 并按模式填充数据 / CoW `MAP_FIXED` / 挂 UFFD;
    3. `DeviceManager::new(..., snapshot)`: 恢复 `DeviceTree`、重算 PCI segment MMIO 窗口分配器;
    4. `memory_manager.allocate_address_space()`: 对全部 RAM + `virtio-mem` 区段注册 KVM memslot 并登记到 `ram_allocator`;
    5. `cpu_manager.create_boot_vcpus(snapshot)` -> `create_interrupt_controller` -> `device_manager.create_devices(snapshot)`(重建 virtio/pmem/VFIO 设备, 重放 BDF/BAR/`virtio-mem` `blocks_state`/`IommuState`, 执行 VFIO DMA map 与 virtio-mem DMA handler 注册);
    6. `Vm::restore()`: 恢复时钟、重获磁盘锁、重刷 vmgenid、以暂停态启动已恢复 vCPU;
    7. 显式 `Vm::resume()`(或迁移 `Complete` 触发).
  - 状态切分归属: `MemoryManagerSnapshotData`, `DeviceManagerState`, `DeviceTree`, `BlocksState`, `IommuState` 均为可独立 JSON 序列化的"纯数据"; `GuestRegion`, `AlignedMapping`, `CowSource`, `UffdHandler`, `VfioContext` 均为绑定宿主进程 fd/mmap/线程的"所有者".
- 证据:
  - `cloud-hypervisor/vmm/src/memory_manager.rs:1081-1358,2602-2659,3264-3376,3847-3980,4080-4201`
  - `cloud-hypervisor/vmm/src/sparse.rs:24-120`, `cloud-hypervisor/vmm/src/pagemap.rs:24-60`
  - `cloud-hypervisor/vmm/src/vm.rs:462-485,871-917,1024-1056,1357-1416,2567-2607,2640-2666,2987-3079`
  - `cloud-hypervisor/vmm/src/lib.rs:1002-1533,1739-1978,2098-2173`
  - `cloud-hypervisor/vm-migration/src/protocol.rs:15-75,138-156`
  - `cloud-hypervisor/docs/snapshot_restore.md:41-219`, `cloud-hypervisor/docs/live_migration.md:16-60,302-333`
- 对我们的含义:
  - "先映射并装填(含 CoW `MAP_FIXED` / UFFD) -> 再统一注册 KVM memslot -> 再建设备与 DMA 映射" 的两阶段分离非常干净, 避免了 `MAP_FIXED` 与活 KVM memslot 冲突, 值得直接采用.
  - `memfds` 本地热升级把 `(slot, fd)` 在 `Config` 之前经 `SCM_RIGHTS` 移交、再按 `GuestRamRegionState` 匹配重建的模式非常成熟, 但如 Q6 所见, 我们应使用稳定的区段/后备 ID 并在恢复时真正重放 slot ID.

## Q11 资源记录
- 做法:
  - 固定架构布局(x86-64, `arch/src/x86_64/layout.rs` 与 `arch_memory_regions`):
    - Low RAM `0..640KiB`(内含固定引导结构: GDT/IDT, PVH `0x6000`, zero page `0x7000`, cmdline `0x20000`, MPTable `0x9fc00`), EBDA `640KiB..1MiB`(RSDP `0xa0000`, SMBIOS `0xf0000`), High RAM `1MiB..3GiB`, 32-bit PCI 设备窗口 `3GiB..3GiB+640MiB`, PCI ECAM `3GiB+640MiB..3GiB+896MiB`(每 segment 1MiB), KVM TSS + identity map, IOAPIC `0xfec0_0000`, TPM `0xfed4_0000`, APIC `0xfee0_0000`, 64-bit RAM 起点 `4GiB`, AMD HyperTransport 保留洞 `1012GiB..1TiB`, PCI I/O 端口 `0x1000..=0xffff`.
    - 平台 MMIO 窗口位于 `(1<<phys_bits) - 64KiB - 1MiB` 顶部 1MiB(`PLATFORM_DEVICE_AREA_SIZE`), 64-bit PCI 设备区为 `[start_of_device_area, start_of_platform_device_area - 1]`.
  - 动态分配器与快照恢复策略(混合: 部分重放, 部分重算!):
    1. **RAM GPA & `start_of_device_area` & `arch_mem_regions` & ACPI `hotplug_slots`**: **记录并重放**. 存在 `MemoryManagerSnapshotData`, 恢复时按 `guest_ram_region_states` 精确还原 GPA/size/file_offset, 并在 `allocate_address_space` 传 `Some(start_addr)` 重新登记进 `ram_allocator`.
    2. **PCI BDF、BAR、virtio-pmem GPA 区间**: **记录并重放**. 存在 `DeviceManagerState.device_tree: HashMap<String, DeviceNode>`(含 `pci_bdf` 与 `resources: Vec<Resource>`, 含 `Resource::PciBar` 和 `Resource::MmioAddressRange`). 恢复时 `pci_resources()` 查 `device_tree` 传 `Some(device_id)` 占用原 BDF, `allocate_pci_bars()` 与 `make_virtio_pmem_device()` 传 `Some(base)` 按原地址向 `mem32_allocator`/`mem64_allocator` 预留; 运行时 BAR 重编程也会同步更新 `device_tree`.
    3. **PCI segment 的 mem32/mem64 窗口边界**: **恢复时重算**. `DeviceManager::new` 依据 `start_of_device_area`、`phys_bits`、`num_pci_segments` 与 `aperture_weight` 重新调用 `create_mmio_allocators()`, 依赖配置与 `phys_bits` 一致.
    4. **平台 MMIO 地址(`MemoryManager.acpi_address`, `DeviceManager.acpi_address`, `CpuManager` ACPI)与传统 IRQ/GSI**: **恢复时重算**! `SystemAllocator` 本身没有序列化, 依赖启动与恢复时按完全相同的调用顺序重新 `allocate_platform_mmio_addresses` / `allocate_irq`.
    5. **KVM memslot ID**: **既未重放也未重置**(从 `saved.next_memory_slot` 继续递增分配新槽位, 见 Q6).
- 证据:
  - `cloud-hypervisor/arch/src/x86_64/layout.rs:25-133`, `cloud-hypervisor/arch/src/x86_64/mod.rs:1295-1336`
  - `cloud-hypervisor/vmm/src/memory_manager.rs:286,697-699,2266-2295,2334-2390,2522-2556,3340-3357`
  - `cloud-hypervisor/vmm/src/device_tree.rs:17-59`
  - `cloud-hypervisor/vmm/src/device_manager.rs:858,862-870,1185-1379,3593-3678,4768-4803,5347-5383`
  - `cloud-hypervisor/vm-allocator/src/address.rs:39-258`, `cloud-hypervisor/vm-allocator/src/system.rs:50-148`
- 对我们的含义:
  - Cloud Hypervisor 的一半重放一半重算非常脆弱(例如平台 MMIO 与 IRQ 一旦代码重构改变初始化顺序就会破坏旧快照/跨版本热升级兼容性; `phys_bits` 变化会改变 `mmio64` 窗口进而导致 BAR 重放冲突).
  - 我们坚持把 RAM GPA, 窗口边界, BAR, 平台 MMIO, GSI 与 memslot ID 全部纳入显式 `RangeLedger`/`IdLedger` 记录并重放, 能够彻底消除初始化顺序耦合与 slot 泄漏(强支持 H4).

## 已知缺陷与痛点
- **恢复/热升级时 memslot ID 永久泄漏**: `MemoryManager::new` 恢复 `next_memory_slot` 但把 `memory_slot_free_list` 置空, `restore_memory_regions_and_zones` 又用 `next_memory_slot()` 分配新槽而不复用 `state.slot`(`cloud-hypervisor/vmm/src/memory_manager.rs:1109-1130,2346-2352`, `cloud-hypervisor/vm-allocator/src/guest_memory.rs:96`). 多次快照恢复或热升级后会耗尽 KVM memslot 上限, 且代码未查 `KVM_CAP_NR_MEMSLOTS`.
- **`GuestMemoryNotification` 失败直接 `process::exit(1)`**: 回调无返回值, VFIO/vDPA/vfio-user/vhost-user 任一设备映射失败或 `GuestRegion::drop` 删除 memslot 失败或 `VfioCommon::move_bar` 回滚失败, 均直接杀死整个 VMM(`cloud-hypervisor/vmm/src/device_manager.rs:898,908`, `cloud-hypervisor/virtio-devices/src/vdpa.rs:666,673`, `cloud-hypervisor/pci/src/vfio_user.rs:525,535`, `cloud-hypervisor/virtio-devices/src/vhost_user/mod.rs:564`, `cloud-hypervisor/vm-allocator/src/guest_memory.rs:407`, `cloud-hypervisor/pci/src/vfio.rs:1022`).
- **`virtio-mem` 拔出顺序倒置且缺少错误回滚**: `state_change_request` 与 `unplug_all` 先做 `discard_memory_range` 再做 `ExternalDmaMapping::unmap`, 违反 "先解除 DMA 固定再丢弃页面"; 且多块/多 handler 循环中途出错不回滚 `blocks_state` 与部分 DMA 操作(`cloud-hypervisor/virtio-devices/src/mem.rs:516-604`).
- **`balloon` 与 VFIO/固定内存无互斥校验**: `VmConfig::validate` 和 `BalloonConfig::validate` 均未拒绝 `balloon` 与 VFIO/vDPA/hugepages 组合(`cloud-hypervisor/vmm/src/config.rs:2170-2172,3843-3854`).
- **`virtio-pmem` 热拔泄漏 `mem64_allocator` 地址**: `make_virtio_pmem_device` 从 `mem64_allocator` 分配 2MiB 对齐区间存于子节点的 `Resource::MmioAddressRange`, 但 `eject_device` 只调用 `pci_device.free_bars()`, 从未释放该区间(`cloud-hypervisor/vmm/src/device_manager.rs:3670-3676,3727-3730,5749-5827`).
- **BAR 重编程部分失败后状态不一致**: `AddressManager::move_bar` 先改 `allocator` 和 `mmio_bus`, 若后续 `update_device` 失败, `PciBus` 回滚了设备配置空间 BAR 值, 但 `allocator` 与 `mmio_bus` 仍停留在新地址(`cloud-hypervisor/vmm/src/device_manager.rs:843-858`, `cloud-hypervisor/pci/src/bus.rs:255-274`).
- **ACPI 热插无回滚且已被弃用**: `hotplug_ram_region` 在 `add_ram_region` 提交后若 `ram_allocator` 或 GED 通知失败无回滚; ACPI 内存热拔从未实现(`EJECT_FLAG` 仅 warn), 且官方已标为 deprecated(`cloud-hypervisor/vmm/src/memory_manager.rs:836-838,2188-2192,3087-3109`, `cloud-hypervisor/docs/memory.md:55`).
- **`vm-memory` 部分读写 bug 规避 (issue #174)**: 多处需手写循环替代 `read_exact_from`/`write_all_to`(`cloud-hypervisor/vmm/src/memory_manager.rs:1211-1231,4066-4074`, `cloud-hypervisor/vmm/src/migration/transport.rs:1459-1486`).
- **其他已知限制/规避**:
  - `hugepages` 必须 `MAP_SHARED` 规避 VFIO pin 触发 CoW(#4805, `cloud-hypervisor/vmm/src/memory_manager.rs:2803-2807`); 推断: 若同时配置了常规 `file` + `shared=false` + `hugepages=true`, `create_ram_region_raw` 会走 `MAP_PRIVATE` 而 `backed_by_shared_memory()` 仍返回 `true`, 存在校验不一致.
  - 64-bit 地址空间顶部减去 64KiB 规避 Linux 边界 bug 及满足 Windows 64K 对齐(`cloud-hypervisor/vmm/src/memory_manager.rs:692-699`).
  - vIOMMU + VFIO 活迁移与快照均不支持(#8567, `cloud-hypervisor/pci/src/vfio.rs:2985-2986`, `cloud-hypervisor/docs/vfio.md:256-258`, `cloud-hypervisor/docs/iommu.md:304-315`); CoW/UFFD 恢复均不支持直通设备与 prefault(`cloud-hypervisor/docs/snapshot_restore.md:147-218`).
  - `BlocksState::memory_ranges` 将 `Vec<bool>` 临时转 `Vec<u64>` 位图(存在 TODO, `cloud-hypervisor/virtio-devices/src/mem.rs:391-393`); `GsiAllocator` 仅支持单 IOAPIC(HACK, `cloud-hypervisor/vm-allocator/src/gsi.rs:268`).

## 对假设 H1-H5 的证据
- **H1 (预留 VMA 与 VM 同寿, 回收只做页丢弃与 memslot 变更)**: **支持**.
  - Cloud Hypervisor 的现代内存弹性机制(`virtio-mem` 与 `balloon`)实际都采用此模式: `virtio-mem` 启动时一次性 mmap 最大 `hotplug_size` 并保持到 VM 结束, 收缩仅做 `fallocate(PUNCH_HOLE)` / `madvise(MADV_DONTNEED)` + VFIO DMA unmap, 整个生产代码中 `GuestMemory::remove_region` 从未被调用(`cloud-hypervisor/vmm/src/memory_manager.rs:2456-2487`, `cloud-hypervisor/virtio-devices/src/mem.rs:425-560`, `cloud-hypervisor/vm-allocator/src/guest_memory.rs:499`).
- **H2 (不引入优先级叠加; 宿主放置不重叠 + BAR 窗口约束与对称冲突排除)**: **支持 (不引入叠加), 但冲突处理策略不同**.
  - Cloud Hypervisor 完全不采用 QEMU 式的优先级叠加与 FlatView: 宿主 RAM 与保留洞经 `arch_mem_regions` + `ram_allocator` 保证不相交, PCI 窗口被置于 `[start_of_device_area, end_of_device_area]` 且 `_CRS` 剔除保留洞, VFIO BAR 的 MSI-X 表和 NVIDIA quirk 也通过 `carve_out_sparse_areas` 拆段映射实现陷入而非叠加(`cloud-hypervisor/vmm/src/pci_segment.rs:67-87,565-579`, `cloud-hypervisor/pci/src/vfio.rs:2640-2738`).
  - 差异点: 对 guest 重编程冲突/越界 BAR, Cloud Hypervisor 采用 `AddressAllocator::move_range` 拒绝并回滚配置空间保持旧地址("先到先得/拒绝覆盖"), 而非我们的"对称不解码", 且暴露出回滚不完整的痛点(`cloud-hypervisor/pci/src/bus.rs:255-274`, `cloud-hypervisor/vmm/src/device_manager.rs:843-858`).
- **H3 (采用 vm-memory 0.18 作为访问层, 自有模型负责布局/事务/记录)**: **支持**.
  - Cloud Hypervisor 已升级到 `vm-memory 0.18.0`, 正是用自定义 `GuestRegion` + `GuestMemory` 包装 `GuestMemoryAtomic<GuestRegionCollection<GuestRegion>>` 来承担 KVM memslot、通知与脏页管理, 把 `vm-memory` 限制在访问与 `AtomicBitmap` 层(`cloud-hypervisor/Cargo.toml:108`, `cloud-hypervisor/vm-allocator/src/guest_memory.rs:56-69,454-561`). 同时其多处 `#174` 规避和手动 `mark_dirty` 也提醒我们不要盲信 `vm-memory` 的 `read_exact_from`/外部 I/O 路径.
- **H4 (slot ID 与 GPA 分配作为记录重放, 不在恢复时重算)**: **强支持 (反面教训 + 正面实践)**.
  - 正面: RAM GPA 与 PCI BDF/BAR 已通过 `MemoryManagerSnapshotData` 与 `DeviceTree` 记录并精确重放(`cloud-hypervisor/vmm/src/memory_manager.rs:1081-1154`, `cloud-hypervisor/vmm/src/device_manager.rs:5347-5383`).
  - 反面: 未重放 slot ID 导致每次恢复永久泄漏槽位(`cloud-hypervisor/vmm/src/memory_manager.rs:2346-2352`), 未记录平台 MMIO 与 IRQ 导致恢复高度依赖初始化顺序(`cloud-hypervisor/vmm/src/device_manager.rs:1337-1411`).
- **H5 (vIOMMU 映射表是 guest 驱动的独立状态, 不并入主内存图)**: **支持**.
  - `virtio-iommu` 的 `IommuMapping`(含 `endpoints` 与 `domains` BTreeMap)完全独立于 `MemoryManager` 维护, 独立序列化为 `IommuState` 存入 `DeviceManager` 快照树, 并在恢复时独立校验非重叠重建(`cloud-hypervisor/virtio-devices/src/iommu.rs:1054-1063,1240-1319,1393-1416,1559-1567`); 设备侧通过 `AccessPlatform` 查表翻译后再访问主内存图, VFIO 侧通过 `add_external_mapping` 单独驱动 `ExternalDmaMapping`.

## 问题清单之外的新发现
- **x86-64 AMD HyperTransport 1012GiB-1TiB 保留洞**: 不仅 boot RAM 需要跨过 `0xfd_0000_0000..0x100_0000_0000`, 热插 RAM、virtio-mem、PCI 64-bit MMIO `_CRS` 以及 `_SB_.MRSV` 也都必须避开该范围(`cloud-hypervisor/arch/src/x86_64/layout.rs:128-129`, `cloud-hypervisor/vmm/src/memory_manager.rs:416-447,3801-3833`, `cloud-hypervisor/vmm/src/pci_segment.rs:67-87,565-579`). 大内存 VM(>= 1TiB)或 64-bit PCI 窗口布局必须计入此约束.
- **CoW 快照 + `FICLONE` + `/proc/self/pagemap` 增量重快照**: Cloud Hypervisor 2026 新增的 `CopyOnWrite` 恢复后, 再次快照时不导出全量内存, 而是对源快照文件做 `FICLONE` reflink 并读取 `/proc/self/pagemap` 仅覆写私有脏页(`cloud-hypervisor/vmm/src/memory_manager.rs:1246-1283,3916-3925,4080-4108`, `cloud-hypervisor/vmm/src/pagemap.rs:24-60`). 该技巧对我们的本地快照/克隆树极具参考价值, 但需注意其在 `MAP_PRIVATE` 文件上与 VFIO pin 和 `pvmemcontrol` 冲突.
- **宿主大页(64K) vs guest 4KiB 页面的 balloon 对齐合并**: `virtio-balloon` 协议 PFN 固定按 4KiB 编码, 当宿主页大小 > 4KiB 时必须排序合并并仅丢弃被完整覆盖的宿主整页, 否则会误伤同一宿主页上的活跃 guest 页(`cloud-hypervisor/virtio-devices/src/balloon.rs:335-404`).
- **vhost-user 脏页日志防恶意后端 UB**: 即使更换了 `shm_log` memfd, 恶意 vhost-user 后端仍可能继续写入旧映射, Cloud Hypervisor 特意使用 `as_volatile_slice().copy_to` 而非普通 `&[u8]` 切片读取位图以遵守 Rust 内存模型(`cloud-hypervisor/virtio-devices/src/vhost_user/vu_common_ctrl.rs:1063-1067`).
- **`AlignedMapping` 保证大页对齐映射**: VFIO BAR 等基于 fd 的共享映射用 `PROT_NONE` 过量预留 -> 裁剪首尾 -> `MAP_FIXED` 覆映来获取 2MiB/1GiB 宿主虚拟地址对齐, 从而让 KVM EPT 启用大页映射(`cloud-hypervisor/vm-allocator/src/aligned_mapping.rs:94-161`, `cloud-hypervisor/pci/src/vfio.rs:2855-2863`).
- **`VmOwnership` 以类型编码迁移期独占**: 通过把 `Vm` 从 `Vmm` 枚举中移出给迁移线程, 避免了到处写 `if is_migrating` 检查, 并根除了迁移线程与控制面 API 线程的并发修改竞态(`cloud-hypervisor/vmm/src/lib.rs:681-695`).

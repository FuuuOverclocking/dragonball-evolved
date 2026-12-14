# QEMU 内存设施调研

> 状态: M0 原始调研报告, 由研究子代理生成, 引用未全部人工核对.

> 版本: QEMU 11.1.92 (`qemu/VERSION:1`). 以下路径均相对 `.references/`.

## 概览
- 核心分层: 声明式 DAG (`MemoryRegion`), 展平投影 (`FlatView` + `AddressSpaceDispatch`), 视图容器 (`AddressSpace`), 后端存储 (`RAMBlock` + 全局 `RAMList`), 下游同步 (`MemoryListener` + `RamDiscardManager`).
- `MemoryRegion` (`qemu/include/system/memory.h:560-609`): 统一表达 RAM, ROM, ROMD, MMIO, container, alias, `IOMMUMemoryRegion` (`qemu/docs/devel/memory.rst:30-86`). 生命周期挂靠 QOM `owner`, `memory_region_ref/unref` 实际增减 `owner` 引用计数 (`qemu/system/memory.c:1721-1743`).
- `RAMBlock` (`qemu/include/system/ramblock.h:25-103`): 持有宿主映射 `host`, `fd`/`fd_offset`, `used_length`/`max_length`, 可选 `guest_memfd_private` 及迁移位图 (`bmap`/`clear_bmap`), 挂入全局 `ram_list.blocks` (`qemu/include/system/ramlist.h:43-53`), 并拥有内部 `ram_addr_t` 地址空间 (`qemu/include/system/ram_addr.h:21`).
- `FlatView` (`qemu/include/system/memory.h:936-944`): 将 `AddressSpace.root` 按优先级递归裁剪/展平为不相交有序 `FlatRange[]`, 并构建多级基数树 `AddressSpaceDispatch` (`qemu/system/memory.c:749-773`).
- 数据流: 拓扑修改在 BQL 下包裹在 `memory_region_transaction_begin/commit` 内 -> 重建全部唯一 `FlatView` -> 对每个 `AddressSpace` 做新旧 `FlatView` 差分 -> 以 `region_del` (逆序)/`region_add`/`log_start`/`log_stop` (正序) 通知 KVM, VFIO, vhost 等 `MemoryListener` -> `qatomic_rcu_set` 发布新 `FlatView` -> 旧 `FlatView` 与 `RAMBlock` 经 `call_rcu` 延迟回收 (`qemu/system/memory.c:1085-1175`, `qemu/system/physmem.c:2623`).
- 并发与隔离: 控制面靠单全局锁 BQL 串行化; 数据面读通过 RCU 读锁无锁查 `FlatView`; 协同丢弃靠 `RamDiscardManager` 在 `virtio-mem`/`guest_memfd` 与 VFIO 间传递 populate/discard 通知 (`qemu/include/system/ram-discard-manager.h:140-188`).

## Q1 事实来源与派生视图
- 做法:
  - **两套事实来源并存**:
    1. 拓扑事实来源是 `MemoryRegion` DAG (主系统空间根为 `system_memory`, 设备 DMA 空间各有独立 `AddressSpace`), 配合 `RAMBlock` 的 `used_length` 与 `RamDiscardManager` 的块级 populated 位图 (`qemu/system/physmem.c:3109-3120`, `qemu/include/system/ram-discard-manager.h:140-172`).
    2. 宿主后备与脏页事实来源是全局 `RAMList` (`ram_list.blocks` 与三套按块分片的 `dirty_memory[VGA/CODE/MIGRATION]` 位图), 索引键是独立于 GPA 的 `ram_addr_t` (`qemu/include/system/ramlist.h:37-53`, `qemu/include/system/ram_addr.h:21-29`).
  - **派生视图与投影性质**:
    - `FlatView` + `AddressSpaceDispatch`: `MemoryRegion` 树的纯投影 (确定性渲染 + 相邻 `can_merge` 合并), 通过 `flat_views` 哈希表按归一化根 `MemoryRegion` 去重共享 (`qemu/system/memory.c:704-773`, `1063-1083`).
    - KVM memslot (`KVMMemoryListener`): `AddressSpace` (`address_space_memory` 及 x86 SMM 专用的 `smram`) 的 `FlatView` 投影; 仅对 RAM / 可直读 ROMD 生成 slot, 并做宿主页内缩对齐和 `kvm_max_slot_size` 切分 (`qemu/accel/kvm/kvm-all.c:1649-1771`, `qemu/target/i386/kvm/kvm.c:2901`).
    - VMM / 设备 Worker 访问视图: 直接读取 `AddressSpace.current_map` (`FlatView`) 或持有 `MemoryRegionCache` (缓存 `FlatView` + `MemoryRegion` 引用 + 宿主指针) (`qemu/system/physmem.c:3471-3500`, `3890-3954`).
    - vhost / vhost-user 视图 (`vhost_memory_listener`): 投影 `FlatView` 中 RAM/非 ROMD/具 fd 的 section, 合并后通过 `vhost_set_mem_table` 整表下发 (`qemu/hw/virtio/vhost.c:743-971`, `1830-1835`).
    - VFIO DMA 映射视图 (`VFIOContainer.listener`): 无 vIOMMU 时监听 `address_space_memory`, 对普通 RAM 是投影, 对带 `RamDiscardManager` 的区域则是 `FlatView` 与 `RamDiscardSource` populated 状态的交集投影; 有 vIOMMU 时监听设备独立 `AddressSpace` 中的 `IOMMUMemoryRegion`, 映射完全由 guest 驱动的 IOMMU 页表状态决定, **非主内存图投影** (`qemu/hw/vfio/listener.c:524-620`, `qemu/hw/virtio/virtio-iommu.c:407-472`).
    - 迁移 / 快照视图: 不直接遍历 GPA `FlatView`, 而是按 `RAMList` 中可迁移 `RAMBlock` 遍历导出, 再用 `RamDiscardManager` 过滤未插块 (`qemu/migration/ram.c:963-980`, `2924-2928`).
- 证据:
  - `qemu/system/memory.c:597-687`, `704-773`, `1063-1175`
  - `qemu/include/system/ramlist.h:37-53`, `qemu/include/system/ramblock.h:25-103`
  - `qemu/accel/kvm/kvm-all.c:1649-1771`, `qemu/hw/virtio/vhost.c:743-971`
  - `qemu/hw/vfio/listener.c:524-620`, `qemu/hw/virtio/virtio-iommu.c:407-472`
  - `qemu/migration/ram.c:963-980`, `2924-2928`
- 对我们的含义:
  - `MemoryRegion` 树将拓扑, 硬件别名, 权限, 脏页掩码与 QOM 生命周期混在一个可变图里, 难以形式化建模; 我们应将"GPA 布局 (纯数据)"与"后端存储 (`Backing`)"显式分离, 避免 QEMU 式 `ram_addr_t` 隐式第二地址空间.
  - QEMU 的实践证实: KVM, VMM Worker, vhost-user 和无 vIOMMU 的 VFIO 均是主图 (加 populated 掩码) 的投影, 而 vIOMMU 映射表是独立状态, 且迁移/快照应按后端存储 + 有效块集进行而非按 GPA 切片.

## Q2 地址空间组合
- 做法:
  - **优先级叠加 + 展平算法**: `MemoryRegion` 子区域链表按 `priority` 降序插入; 注意 `qemu/system/memory.c:2506` 使用 `>=`, 同优先级时**后插入者覆盖先插入者**. `render_memory_region` 先递归渲染高优先级子区域, 再把低优先级区域填入空隙 (`qemu/system/memory.c:638-687`).
  - **x86 重叠来源逐一核实**:
    1. **PCI 地址空间与 RAM 叠加**: `pc_pci_as_mapping_init` 将覆盖整个 `0..UINT64_MAX` 的 `pci_address_space` 以 priority `-1` 叠在 `system_memory` 下方 (RAM alias `ram-below-4g`/`ram-above-4g` 为 priority `0`), 利用低优先级自然形成"RAM 盖住 PCI 空间, 空洞露给 PCI" (`qemu/hw/i386/pc.c:556-562`, `797-812`).
    2. **PCI BAR 与 PCI Bridge 窗口叠加**: `pci_update_mappings` 与 `pci_register_bar`(VF) 将每个 BAR 以 priority `1` 叠入 `bus->address_space_mem/io`; 同优先级 BAR 冲突时由插入顺序 (`>=`) 决定后写胜出; PCI 桥窗口别名也以 priority `1` 插入; VGA 固定窗口亦以 priority `1` 叠入 (`qemu/hw/pci/pci.c:1557-1558`, `1610-1621`, `1791-1792`; `qemu/hw/pci/pci_bridge.c:162`).
    3. **SMRAM / TSEG / SMBASE**: Q35 MCH 在 `system_memory` 上以 priority `1` 叠加 `smram-region` (0xa0000-0xbffff), `smram-open-high` (0xfeda0000), `tseg-blackhole` (动态大小/基址, `blackhole_ops` 读全 `0xffffffff`), `smbase-blackhole` (注释明言 QEMU hack) (`qemu/hw/pci-host/q35.c:283-302`, `412-426`, `579-683`).
    4. **PAM 影子区**: 13 个 `PAMMemoryRegion` 在 0xc0000-0xfffff 上各放 4 个 priority `1` 的 alias (RAM/ROM/PCI), 通过开关 `enabled` 切换 (`qemu/hw/pci-host/pam.c:33-70`).
    5. **Legacy BIOS / Option ROM / pflash**: `x86_isa_bios_init` 和 `pc_isa_bios_init` 以 priority `1` 在 1 MiB 之下叠加 128 KiB `isa-bios`; `pc.c` 以 priority `1` 在 0xc0000 叠加 `pc.rom`; `pflash_cfi01` 通过 `memory_region_rom_device_set_romd` 在直读 ROM 与全陷入 MMIO 间切换 (`qemu/hw/i386/x86-bios.c:20-31`, `qemu/hw/i386/pc_sysfw.c:61-65`, `qemu/hw/i386/pc.c:883-886`, `qemu/hw/block/pflash_cfi01.c:255`, `479`, `1044-1046`).
    6. **VFIO BAR 内 MSI-X 表与 Quirks**:
       - 若内核未提供 `VFIO_REGION_INFO_CAP_MSIX_MAPPABLE`, `vfio_pci_fixup_msix_region` 按宿主页对齐将 BAR mmap **拆分为 0/1/2 段**, 避开 MSI-X 表所在页 (`qemu/hw/vfio/pci.c:1585-1662`); 若内核支持 `CAP_MSIX_MAPPABLE`, 则整 BAR mmap 后在 `bar->mr` 上由 `msix_init` 后加入同优先级 `0` 的 `msix_table_mmio` **叠加覆盖** (`qemu/hw/vfio/pci.c:1590-1597`, `1881-1886`, `2013`, `qemu/hw/pci/msix.c:385-388`), 且默认禁用 `msix_pba_mmio` 以免破坏同页相邻寄存器 mmap 性能 (`qemu/hw/vfio/pci.c:1897-1913`), 亦提供 `vfio_pci_relocate_msix` 将 MSI-X 迁至独立页/BAR (`qemu/hw/vfio/pci.c:1664-1755`).
       - `vfio_sub_page_bar_update_mapping`: 对 `< PAGE_SIZE` 且页对齐的 VFIO BAR 扩充为整页 mmap 以进 KVM memslot, 同时把其优先级从 `1` **降为 `0`** 以防遮挡同页内其他 BAR (`qemu/hw/vfio/pci.c:1364-1415`).
       - `pci-quirks.c`: 对特定硬件 (ATI/AMD, NVIDIA, RTL8168) 在 `bar->region.mem` 上以 priority `1` 叠加 MMIO quirk 陷入配置空间镜像 (`qemu/hw/vfio/pci-quirks.c:431-440`, `471-472`, `774-796`, `928-949`, `1112-1119`).
    7. **virtio-pci host notifier MR**: vhost-vdpa/vhost-user 场景在 `notify.mr` 上以 priority `1` 叠加每个队列的 doorbell mmap MR (`qemu/hw/virtio/virtio-pci.c:1343-1362`).
  - **去掉 VGA/PAM/SMM/pflash/isa-bios 后还会剩下的重叠**:
    - (a) Guest 写 BAR 导致的 BAR 间冲突及 BAR 写到窗口外;
    - (b) VFIO BAR 内 MSI-X 表 (及可选 PBA) 陷入;
    - (c) 小于 4 KiB 的 VFIO sub-page BAR 扩页冲突;
    - (d) 特定 VFIO 硬件 quirk 窗口或 virtio-pci doorbell mmap 覆盖 (若未来支持).
  - **未映射访问语义**: QEMU 的 `io_mem_unassigned` (`unassigned_mem_ops`) 读返回 `0` 并返回 `MEMTX_DECODE_ERROR` (`qemu/system/memory.c:1314-1341`, `1422-1425`), 只有 PIO `unassigned_io_ops` 返回 `-1ULL` (`qemu/system/ioport.c:46-60`) 和 Q35 `blackhole_ops` 返回 `0xffffffff` (`qemu/hw/pci-host/q35.c:283-286`). 推断: QEMU 的 PCI MMIO 未解码读返回 `0` 并非严格 PCIe 规范全 1 行为.
- 证据:
  - `qemu/system/memory.c:597-687`, `1314-1341`, `2505-2512`
  - `qemu/hw/i386/pc.c:556-562`, `797-812`, `883-886`; `qemu/hw/pci/pci.c:1554-1559`, `1610-1622`, `1688-1799`
  - `qemu/hw/pci-host/q35.c:283-302`, `412-426`, `579-683`; `qemu/hw/pci-host/pam.c:33-70`
  - `qemu/hw/i386/x86-bios.c:20-31`; `qemu/hw/i386/pc_sysfw.c:43-76`; `qemu/hw/block/pflash_cfi01.c:255`, `479`
  - `qemu/hw/vfio/pci.c:1364-1415`, `1585-1755`, `1873-1929`, `1997-2022`; `qemu/hw/vfio/region.c:367-478`; `qemu/hw/vfio/pci-quirks.c:431-440`, `1112-1119`
  - `qemu/hw/pci/msix.c:385-388`; `qemu/hw/virtio/virtio-pci.c:1343-1362`; `qemu/hw/pci/pci_bridge.c:148-163`
- 对我们的含义:
  - 彻底印证了 H2 的可行性: 去掉旧芯片组包袱后, 没有任何正当理由保留全局优先级树.
  - 剩余 4 项均可无叠加表达: (a) 由"host bridge 窗口约束 + BAR 对称冲突排除"纯函数处理; (b) VFIO MSI-X 按 `vfio_pci_fixup_msix_region` 思路直接把 BAR mmap 拆成不含 MSI-X 页的 0/1/2 个子段, 非 mmap 部分统一走 VFIO pread/pwrite 陷入; (c) sub-page VFIO BAR 不做优先级 0 扩页, 直接保持陷入 (或确保 guest BAR 分配按 4 KiB 独占页对齐); (d) 未来若需 quirk 或 doorbell mmap 同样按段拆分.
  - QEMU `pci_bar_address` 的诸多特殊值过滤 (`new_addr == 0`, 32-bit wrap-around, 64-bit sizing 触发 `bit 63` 被 `vfio_listener_skipped_section` 特判跳过, `qemu/hw/pci/pci.c:1702-1748`, `qemu/hw/vfio/listener.c:86-92`) 提醒我们: host bridge `_CRS` 窗口校验天然拦截了 BAR sizing 写全 1 产生的伪地址, 不需要这类脆弱特判.

## Q5 视图发布与回收 (并发协议)
- 做法:
  - **读者-写者协议 (RCU + 引用计数)**:
    - 写者持 BQL 修改 `MemoryRegion` 树, 在 `memory_region_transaction_commit` 内重建新 `FlatView` 并经 `qatomic_rcu_set(&as->current_map, new_view)` 原子发布 (`qemu/system/memory.c:1113-1117`, `1147-1175`).
    - 瞬时读者 (`address_space_read_full`/`write`) 仅持 `RCU_READ_LOCK_GUARD()`, 直接解引用 `address_space_to_flatview(as)` (`qemu/system/physmem.c:3471-3500`).
    - 跨 RCU 临界区的长寿命读者 (`address_space_map`, `MemoryRegionCache`, `memory_region_find`) 通过 `flatview_ref` (`qatomic_fetch_inc_nonzero` 重试循环) 与 `memory_region_ref(mr)` (增加 `mr->owner` QOM 引用) 保活对象 (`qemu/system/memory.c:824-836`, `2723-2733`; `qemu/system/physmem.c:3759-3821`, `3897-3954`).
  - **内存与映射回收**:
    - `FlatView` 引用归零后通过 `call_rcu(view, flatview_destroy, rcu)` 延迟释放 `AddressSpaceDispatch` 并 `memory_region_unref` 各 `FlatRange.mr` (`qemu/system/memory.c:293-321`).
    - `RAMBlock` 卸载路径 (`memory_region_finalize` -> `memory_region_destructor_ram` -> `qemu_ram_free`) 先从 `ram_list.blocks` RCU 摘链并递增 `ram_list.version`, 再通过 `call_rcu(block, reclaim_ramblock, rcu)` 延迟执行 `munmap`/`close(fd)` (`qemu/system/memory.c:1181-1184`, `1708`; `qemu/system/physmem.c:2579-2625`).
    - 注意: 可调整大小的 `RAMBlock` (`qemu_ram_resize`) 预留 `max_length` 虚拟地址区间, resize 时**不 `munmap`/不 `mremap`**, 只改 `used_length` 和 `mr->size` (`qemu/system/physmem.c:2018-2070`, `2170`, `2370`); `virtio-mem` 也是预留整个 `memdev` 虚拟地址空间, 拔块只做 `ram_block_discard_range` + 可选 memslot 卸载, 直到整个设备 unrealize 才 `munmap` (`qemu/hw/virtio/virtio-mem.c:473-484`, `1021-1044`).
  - **Bounce Buffer (`address_space_map`/`unmap`)**:
    - 若目标不是直访 RAM (如 MMIO/ROM), `address_space_map` 在 `as->max_bounce_buffer_size` (默认 4096B) 限额内原子扣减并堆分配 `BounceBuffer`, 写回在 `address_space_unmap` 时完成, 释放后经 `smp_mb()` 通知 `map_client_list` 重试 (`qemu/include/system/memory.h:894-927`, `qemu/system/physmem.c:3605-3645`, `3781-3861`).
    - 直访 RAM 路径在 `address_space_map` 时 `memory_region_ref(mr)`, 在 `address_space_unmap` 时通过 `memory_region_from_host` 反查 `RAMBlock`/`mr`, 补标脏页再 `memory_region_unref(mr)` (`qemu/system/physmem.c:3816-3843`).
  - **KVM 侧配合 (避免过渡期空洞)**:
    - `kvm_region_commit` 检测待删 `transaction_del` 与待加 `transaction_add` 地址是否重叠; 若重叠则调用 `accel_ioctl_inhibit_begin()`, 锁住全部 vCPU 的 `cpu->in_ioctl_lock` (`QemuLockCnt`) 与全局 `accel_in_ioctl_lock`, 用 `qemu_cpu_kick` 把所有在途 vCPU 踢出 `KVM_RUN` 并等待全部 ioctl 退出后, 再按"先全删后全加"执行 `KVM_SET_USER_MEMORY_REGION(2)`, 最后 `accel_ioctl_inhibit_end()` (`qemu/accel/kvm/kvm-all.c:1904-1973`, `3674-3714`; `qemu/accel/accel-blocker.c:34-154`).
  - **Listener 与 `current_map` 的顺序细节**: `address_space_set_flatview` 先调用 `region_del`/`region_add` 通知所有 listener, **之后**才 `qatomic_rcu_set(&as->current_map, new_view)` (`qemu/system/memory.c:1103-1117`). 依靠 `old_view` 多持一次 ref 保证回调期间旧 MR 不释放 (`qemu/system/memory.c:1097-1127`).
- 证据:
  - `qemu/system/memory.c:293-321`, `824-836`, `1085-1175`, `1721-1743`
  - `qemu/system/physmem.c:2018-2070`, `2579-2625`, `3471-3500`, `3605-3645`, `3759-3954`
  - `qemu/accel/kvm/kvm-all.c:1904-1973`, `3674-3714`; `qemu/accel/accel-blocker.c:34-154`
  - `qemu/docs/devel/memory.rst:168-194`
- 对我们的含义:
  - QEMU 的 RCU + QOM owner 间接引用极易踩坑 (文档明言误调 `object_unparent` 会导致 owner 引用泄漏, 甚至 `vfio_subregion_unmap` 直接 `munmap` + `object_unparent` 存在隐患 `qemu/hw/vfio/region.c:300-303`).
  - 若主 RAM/热插内存采用方案 (d) (映射与 VM 同寿, 不 `munmap`, 仅 discard + memslot 变更), 确实可彻底消除 RAM 悬挂指针; 但对 VFIO BAR mmap (或未来支持设备热拔后回收 BAR mmap), 仍需决定是否对 BAR mmap 用 `Arc` 计数保活 (方案 b) 或 quiesce (方案 a).
  - KVM 侧 `accel_ioctl_inhibit` 机制证明: 只要存在"先删旧 slot 再建重叠新 slot"的路径 (例如 BAR 重映射或只读标志切换), 必须暂停/抑制 vCPU 进入 `KVM_RUN`, 否则 guest 会观测到瞬时空洞而触发错误 MMIO exit.

## Q6 KVM memslot 策略
- 做法:
  - **FlatView section 到 memslot 的映射**:
    - `kvm_set_phys_mem` 仅处理 RAM 或 (`kvm_readonly_mem_allowed` 下的) ROM/ROMD (`!mr->romd_mode` 时按 `add = false` 卸载 slot 使访问陷入 MMIO) (`qemu/accel/kvm/kvm-all.c:1660-1668`).
    - **页对齐裁剪**: `kvm_align_section` 将起始 GPA 向上对齐到 `qemu_real_host_page_size()`, 末尾向下截断到页边界; 若结果大小为 0 则不注册 slot (整段陷入 MMIO) (`qemu/accel/kvm/kvm-all.c:342-360`, `1670-1673`).
    - **大区间切分**: 按 `kvm_max_slot_size` 切分多个连续 slot (x86 默认 `~0` 不切分, `qemu/accel/kvm/kvm-all.c:113`, `1685`, `1736`).
    - **virtio-mem `dynamic-memslots`**: 默认 `off` 时整个 `memdev` 仅占 1 个静态 memslot; 开启 `on` 后 (要求 `VIRTIO_MEM_F_UNPLUGGED_INACCESSIBLE`), 把 `memdev` 切成若干 `>= 1 GiB` (`VIRTIO_MEM_MIN_MEMSLOT_SIZE`) 且按 `block_size` 对齐的 alias MR, 逐个设置 `memory_region_set_unmergeable(..., true)` 防止 `flatview_simplify` 合并, 从而按需激活/卸载单个 memslot 而不扰动相邻 slot (`qemu/hw/virtio/virtio-mem.c:87`, `376-460`, `782-812`, `886-892`, `1348-1397`).
  - **KVM_MEM_* 标志与受限更新**:
    - 支持 `KVM_MEM_LOG_DIRTY_PAGES`, `KVM_MEM_READONLY`, `KVM_MEM_GUEST_MEMFD` (`qemu/accel/kvm/kvm-all.c:796-812`, `1744-1763`).
    - `KVM_MEM_LOG_DIRTY_PAGES` 可通过 `kvm_slot_update_flags` 原地修改; 但修改 `KVM_MEM_READONLY` 在 KVM 中不被允许原地切换, `kvm_set_user_memory_region` 必须先发 `memory_size = 0` 删除再重建 (`qemu/accel/kvm/kvm-all.c:396-415`, `815-827`).
    - KVM 不提供跨后端的原子替换, 因此 `kvm_region_commit` 靠 `transaction_del`/`transaction_add` 重叠检测 + `accel_ioctl_inhibit` 模拟原子更新 (`qemu/accel/kvm/kvm-all.c:1904-1973`).
  - **slot 数量上限与跨子系统配额**:
    - 启动时查询 `KVM_CAP_NR_MEMSLOTS`, 未返回时退回 `KVM_MEMSLOTS_NR_MAX_DEFAULT` (32); `kml->slots` 初始按默认容量分配, 满时 `kvm_slots_double` 翻倍扩容直到 `nr_slots_max`, 用尽直接 `abort()` (`qemu/accel/kvm/kvm-all.c:86`, `214-319`, `2971-2976`).
    - `memory-device.c` 在 `pre_plug` 时同时检查 `kvm_get_free_memslots()` 与 `vhost_get_free_memslots()`, 扣除已预留给 `dynamic-memslots` 设备的 `reserved_memslots`, 并用 `MEMORY_DEVICES_SOFT_MEMSLOT_LIMIT` 在设备间启发式分配 slot 预算 (`qemu/hw/mem/memory-device.c:85-202`, `485-515`).
  - **slot ID 管理**: 运行时从 `kml->slots[]` 线性扫描首个 `memory_size == 0` 的空闲槽位动态分配, 不持久化, 迁移/恢复时按新 `FlatView` 重新分配 (`qemu/accel/kvm/kvm-all.c:283-319`, `321-336`).
  - **大页对齐**: `RAMBlock` 分配时按后端 `file_align`/`QEMU_VMALLOC_ALIGN` 对齐 `host` 虚拟地址; VFIO BAR mmap 在 `vfio_region_mmap` 中专门先 `mmap(PROT_NONE, size + align)` 再裁剪对齐到 `MIN(pow2ceil(size), 1 GiB)` 以利内核 PMD/PUD huge pfnmap (`qemu/system/physmem.c:2355-2361`, `2503`; `qemu/hw/vfio/region.c:383-415`).
- 证据:
  - `qemu/accel/kvm/kvm-all.c:86`, `113`, `214-360`, `383-440`, `796-893`, `1649-1771`, `1904-1973`, `2971-2976`
  - `qemu/hw/virtio/virtio-mem.c:87`, `376-460`, `782-812`, `886-892`, `1348-1397`
  - `qemu/hw/mem/memory-device.c:85-202`, `485-515`; `qemu/hw/vfio/region.c:383-415`
- 对我们的含义:
  - 既然我们的 `dragonball-evolved` 追求确定性与重放一致 (H4), slot ID 应由 `IdLedger` 显式记录重放, 不学 QEMU 的运行时线性搜空槽 + 满时 `abort()`.
  - `virtio-mem` 的 `dynamic-memslots` 折中方案极有价值: 既不按 2 MiB 块建 slot (会打爆 KVM/vhost memslot 上限), 也不强迫超大预留区全程挂在 KVM 中 (占内核页表/脏页位图内存), 而是按 `>= 1 GiB` 粗粒度可激活槽位 + 块级 discard 管理.
  - 任何涉及删除再建重叠 slot 的事务 (如 BAR 移动或只读切换), 外壳层必须执行 vCPU inhibit; 无重叠的纯新增/纯删除则无需全局停 vCPU.

## Q7 动态变化的种类与语义
- 做法 (按 6 类操作逐一对照):
  1. **启动布局**:
     - 发起者: VMM 初始化 (`pc_memory_init`), 创建 `ram-below-4g`/`ram-above-4g` 与可选 `device-memory` 容器 (`qemu/hw/i386/pc.c:797-854`).
     - Guest 响应: 无需握手 (vCPU 未运行). 改变视图: 全部视图 (`FlatView`, KVM, VFIO, vhost).
     - 顺序/回滚/固定冲突: 初始化失败直接退出 (`&error_fatal`/`exit(1)`); VFIO 在之后附着并固定初始 RAM.
  2. **ACPI DIMM 热插拔**:
     - 发起者: 控制面 QMP `device_add` / `device_del` (`qemu/hw/i386/pc.c:1180-1271`).
     - Guest 是否可能永不响应: 热插时 VMM 先映射再发 ACPI SCI 通知 (`pc_dimm_plug` -> `acpi_memory_plug_cb`), guest 不上线不影响宿主机正确性; 热拔时 `pc_memory_unplug_request` 置 `is_removing = true` 并发 SCI, **guest 可能永不响应**; 仅当 guest 写 `_EJ0` (`data & 8`) 后才调用 `pc_memory_unplug` -> `memory_device_unplug` 卸载 MR 与 `object_unparent` (`qemu/hw/i386/pc.c:1221-1268`, `qemu/hw/acpi/memory_hotplug.c:168-190`, `272-307`).
     - 改变视图: `FlatView`, KVM, VFIO, vhost, `device-memory` 计数器.
     - 顺序约束与回滚: `pre_plug` 检查地址空间与 KVM/vhost memslot 配额, 失败可干净返回; 但进入 `plug` 后 (`memory_region_add_subregion`) **无事务回滚** — 例如 VFIO 运行时 `dma_map` 失败直接 `hw_error` 杀 VM, KVM 槽位分配/ioctl 失败直接 `abort()` (`qemu/hw/mem/memory-device.c:173-212`, `410-440`; `qemu/hw/vfio/listener.c:653-660`; `qemu/accel/kvm/kvm-all.c:317-318`, `1750-1754`).
     - 与 VFIO 固定冲突: 热插时 VFIO 立即 DMA map 并固定整块 DIMM; 热拔时 guest 须先从 OS 下线并停止设备 DMA 再写 `_EJ0`, 然后 VFIO `region_del` 解除映射与固定 (`qemu/hw/vfio/listener.c:618`, `753`).
  3. **virtio-mem 块插拔**:
     - 发起者: 控制面修改 `requested-size` 并发 `virtio_notify_config`; 实际块级 `PLUG`/`UNPLUG`/`UNPLUG_ALL` 请求由 **guest 驱动发起** (`qemu/hw/virtio/virtio-mem.c:671-727`, `1442-1482`).
     - Guest 是否可能永不响应: **是**, guest 可能不响应 `requested-size` 变更 (尤其缩小请求时 guest 内存紧张无法迁移页).
     - 改变视图: 变更 `RamDiscardManager` populated 位图, 同步更新 VFIO DMA 映射; 若启用 `dynamic-memslots`, 跨 `>= 1 GiB` 槽位边界时才修改 `FlatView`/KVM/vhost memslot (`qemu/hw/virtio/virtio-mem.c:462-523`).
     - 顺序约束与回滚:
       - **Plug**: 可选 prealloc -> 若 `dynamic-memslots` 先激活 memslot -> `ram_discard_manager_notify_populate` (通知 VFIO map/pin; 任一 listener 拒绝则对已通知 listener 回滚 discard, 反激活 memslot, 并 `ram_block_discard_range` 回收已触碰页, 返回 `VIRTIO_MEM_RESP_BUSY`) -> 更新位图 -> 回 `ACK` (`qemu/hw/virtio/virtio-mem.c:486-522`, `qemu/system/ram-discard-manager.c:482-505`).
       - **Unplug**: 先 `ram_block_discard_range` (失败直接返 `BUSY`) -> `ram_discard_manager_notify_discard` (VFIO unmap) -> 清位图 -> 若 `dynamic-memslots` 且整个 memslot 全空则反激活 memslot -> 回 `ACK` (`qemu/hw/virtio/virtio-mem.c:473-484`).
     - 未插块访问语义: `VIRTIO_MEM_F_UNPLUGGED_INACCESSIBLE` (现代默认开启, `dynamic-memslots` 强制要求) 禁止 guest 访问未插块, 仅对旧 x86 + `MAP_PRIVATE` 匿名内存允许 `off` (依赖宿主共享零页) (`qemu/hw/virtio/virtio-mem.c:39-53`, `157-166`, `863-892`).
     - 与 VFIO 固定冲突: 正常情况下通过 `RamDiscardManager` 协同 (仅固定已插块); 但在 **VFIO + vIOMMU** 下恶意 guest 仍可先 IOMMU map 再 virtio-mem unplug 导致页仍被 VFIO 固定 (见 Q8).
  4. **Balloon 充放与 Free Page Reporting / Hinting**:
     - 发起者: 充放由控制面设 `num_pages` 目标并 `virtio_notify_config`, guest 通过 `ivq`/`dvq` 提交 PFN; free page reporting 由 guest 自主通过 `reporting_vq` 上报; free page hinting 由 precopy 迁移钩子 `PRECOPY_NOTIFY_AFTER_BITMAP_SYNC` 启动 (`qemu/hw/virtio/virtio-balloon.c:317-435`, `575-684`, `779-793`).
     - Guest 是否可能永不响应: **是**, 充放与 hinting 均依赖 guest 配合; hinting 通过 `PRECOPY_NOTIFY_BEFORE_BITMAP_SYNC` 主动下发 `STOP` 中止 (`qemu/hw/virtio/virtio-balloon.c:593-612`, `656-675`).
     - 改变视图: **不改变任何 `FlatView`/KVM/VFIO/vhost 拓扑视图**; inflate 与 reporting 仅调用 `ram_block_discard_range` (hugepage 下用单槽 `PartiallyBalloonedPage` 凑整页, 跨页即放弃); deflate 仅发 `MADV_WILLNEED`; hinting 仅调用 `qemu_guest_free_page_hint` 清除迁移脏页位图 (`qemu/hw/virtio/virtio-balloon.c:83-173`, `332-369`, `532-537`; `qemu/migration/ram.c:3014-3059`).
     - 失败与与 VFIO 固定冲突: `ram_block_discard_range` 失败直接忽略; 存在 VFIO/postcopy/bg-snapshot 时 `virtio_balloon_inhibited()` 返回 true (`ram_block_discard_is_disabled()`), inflate 与 reporting **静默跳过丢弃** (仍把 virtqueue 元素还给 guest), 避免与 VFIO 页固定冲突; `poison_val != 0` 时 reporting 也跳过丢弃 (`qemu/hw/virtio/virtio-balloon.c:73-81`, `101-105`, `332-334`, `417-426`).
  5. **virtio-pmem**:
     - 发起者: 控制面冷/热插设备 (走 `memory_device_plug` 放入 `device-memory`), 运行时 guest 通过 `rq_vq` 发起异步 `fsync` 请求 (`qemu/hw/virtio/virtio-pmem.c:38-167`).
     - Guest 响应/视图/回滚/固定: 映射语义与静态 `MemoryDevice` 类似 (单 memslot, `RAM_PMEM` 标志), 卸载时通过 `AIO_WAIT_WHILE(NULL, pmem->inflight > 0)` 等待在途 `fsync` 完成后才释放 (`qemu/hw/virtio/virtio-pmem.c:136-148`). 推断: QEMU 的 `virtio-pmem` 不做块级 discard, 与 VFIO 固定无 discard 冲突.
  6. **宿主后备 BAR 映射与解除 (VFIO BAR mmap / remap)**:
     - 发起者: guest 写 PCI 配置空间 (`PCI_COMMAND_MEMORY` 或 BAR 寄存器) 触发 `pci_update_mappings`, 或设备重置/错误恢复调用 `vfio_mmap_set_enabled` (`qemu/hw/pci/pci.c:1753-1799`, `1858`; `qemu/hw/vfio/pci.c:1948-1955`).
     - Guest 响应: 由 guest 同步发起 (写配置空间陷入), 无需再等 guest.
     - 改变视图: 改变 `FlatView`, KVM memslot (`ram_device` MR 进入 KVM memslot), 以及 VFIO P2P DMA 映射 (其他 VFIO 设备尝试映射该 `ram_device` 以支持 P2P; 映射失败不致命, 仅告警 `qemu/hw/vfio/listener.c:599-633`).
     - 顺序/回滚: 整次 BAR 更新包在单个 `memory_region_transaction_begin/commit` 中; 若新旧 BAR 地址重叠, `kvm_region_commit` 触发 `accel_ioctl_inhibit` 防过渡空洞 (`qemu/hw/pci/pci.c:1759`, `1798`; `qemu/accel/kvm/kvm-all.c:1916-1971`).
- 证据:
  - `qemu/hw/i386/pc.c:1180-1271`, `qemu/hw/acpi/memory_hotplug.c:115-195`, `257-307`
  - `qemu/hw/mem/memory-device.c:173-212`, `410-468`
  - `qemu/hw/virtio/virtio-mem.c:39-53`, `157-166`, `462-631`, `863-892`, `1442-1482`
  - `qemu/hw/virtio/virtio-balloon.c:73-173`, `317-435`, `532-684`, `779-793`
  - `qemu/hw/virtio/virtio-pmem.c:38-167`
  - `qemu/hw/pci/pci.c:1753-1799`; `qemu/hw/vfio/pci.c:1948-1955`; `qemu/hw/vfio/listener.c:599-660`
- 对我们的含义:
  - QEMU 在 `virtio-mem` 中清晰区分了"配置目标 (`requested_size`) 由 VMM 改, 实际状态变更由 guest 发起并返回 `ACK`/`BUSY`/`NACK`/`ERROR`"的异步协议, 并给出了严格的 plug 回滚链 (prealloc -> memslot -> VFIO map -> bitmap), 可直接作为我们 TLA+ 协议蓝本.
  - 相反, QEMU 的 ACPI DIMM 热插在 `MemoryListener` 层没有失败回滚 (VFIO/KVM 失败直接杀 VM), 这正是我们架构中"外壳副作用事务 + 失败回滚/局部故障隔离"需要超越 QEMU 的地方.
  - Balloon 的"存在固定时静默禁止丢弃"与 virtio-mem 的"协调丢弃"的二分法 (`ram_block_uncoordinated_discard_disable` vs `ram_block_coordinated_discard_require`) 非常干净, 值得直接借鉴.

## Q8 DMA 映射与固定
- 做法:
  - **两层互斥计数控制固定与丢弃 (`system/physmem.c:4392-4494`)**:
    - 4 个互斥计数器: `discard_required` (要求一切丢弃可用), `coordinated_discard_required` (仅要求协同丢弃, 如 `virtio-mem` 与 `guest_memfd`, `qemu/hw/virtio/virtio-mem.c:930`, `qemu/system/physmem.c:2206`), `discard_disabled` (禁止一切丢弃, 如 SPAPR TCE VFIO `qemu/hw/vfio/container-legacy.c:67`), `uncoordinated_discard_disabled` (仅禁止非协同丢弃如 balloon, 由 VFIO Type1/Type1v2 与 iommufd 设置, `qemu/hw/vfio/container-legacy.c:51-56`, `qemu/hw/vfio/iommufd.c:579-585`).
    - 组合结果: VFIO Type1/iommufd 允许与 `virtio-mem` 共存, 但让 `virtio-balloon` 进入 inhibited 状态停止丢弃 (`qemu/hw/virtio/virtio-balloon.c:79`).
  - **无 vIOMMU 模式与 `RamDiscardManager` 协议**:
    - VFIO 容器向设备 DMA `AddressSpace` (无 vIOMMU 时即 `&address_space_memory`) 注册 `MemoryListener`, 对普通 RAM 以 `IOVA = GPA` 调用 `vfio_container_dma_map` 整段映射并固定 (`qemu/hw/vfio/listener.c:490-620`).
    - 遇到带 `RamDiscardManager` 的 RAM MR (如 `virtio-mem`) 时, VFIO **不整段映射**, 而是调用 `vfio_ram_discard_register_listener` 注册 `VFIORamDiscardListener` 并重放当前所有已插块 (`qemu/hw/vfio/listener.c:255-329`, `576-589`).
    - **按最小粒度逐块映射**: `vfio_ram_discard_notify_populate` 按 `vrdl->granularity` (即 `virtio-mem` 的 `block_size`) 拆成独立 `dma_map` 调用, 以保证日后可按任意单块 `dma_unmap`; 同时在注册时校验 `vrdl_mappings + max_memslots <= bcontainer->dma_max_mappings` 防止打爆内核 DMA 条目上限 (`qemu/hw/vfio/listener.c:220-253`, `300-327`).
    - **多源 AND 语义 (QEMU 11 新增)**: `RamDiscardManager` 支持同一 MR 挂多个 `RamDiscardSource` (如 `virtio-mem` + `RamBlockAttributes` for `guest_memfd`), 仅当全部源均报告 populated 时才通知 listener map, 任一源 discard 时通知 unmap (`qemu/include/system/ram-discard-manager.h:195-206`, `qemu/system/ram-discard-manager.c:168-183`, `415-426`, `qemu/system/ram-block-attributes.c:17-60`).
    - **Unplug 顺序细节**: `virtio-mem` 在拔块时先 `ram_block_discard_range` 再 `ram_discard_manager_notify_discard` (VFIO `dma_unmap`) (`qemu/hw/virtio/virtio-mem.c:474-478`, `qemu/include/system/ram-discard-manager.h:143-145`). 推断: 先 discard 解除进程页表映射, 再由 VFIO unmap 释放内核页固定计数 (pin), 可避免 unmap 后新触碰产生竞态, 但在 unmap 完成前物理页实际仍被固定.
  - **有 `virtio-iommu` 模式**:
    - `virtio_iommu_find_add_as` 为每个 PCI `devfn` 创建独立 `AddressSpace` (`sdev->as`), 根容器下挂两个互斥子区域: `bypass_mr` (指向 `system_memory` 的 alias, 用于 bypass/passthrough 共享 `FlatView`) 与 `iommu_mr` (`TYPE_VIRTIO_IOMMU_MEMORY_REGION`), 通过开关 `enabled` 切换 (`qemu/hw/virtio/virtio-iommu.c:81-130`, `407-472`).
    - 非 bypass 模式下, VFIO 的 `MemoryListener` 看到的是 `IOMMUMemoryRegion`, 于是注册 `IOMMUNotifier` (`vfio_iommu_map_notify`, 监听 `MAP|UNMAP`) 并调用 `memory_region_iommu_replay` 重放已有映射 (`qemu/hw/vfio/listener.c:524-567`).
    - Guest 发 `VIRTIO_IOMMU_T_MAP`/`UNMAP` 更新每 domain 的 `GTree` 区间映射表, 并通过 `memory_region_notify_iommu` 推送给 VFIO 执行 `dma_map`/`dma_unmap`; 翻译时 `memory_translate_iotlb` 检查目标必须为 RAM 且若带 `RamDiscardManager` 则必须已 populated, 拦截恶意 guest 映射未插块 (`qemu/hw/virtio/virtio-iommu.c:797-900`, `qemu/system/memory.c:2041-2091`).
    - 独立状态持久化: `virtio-iommu` 的 `domains` (`mappings` `GTree` + `endpoint_list` + `bypass`) 与 `config.bypass` 独立序列化在 `vmstate_virtio_iommu_device` 中, 且恢复优先级 `MIG_PRI_VIRTIO_MEM` 高于 `MIG_PRI_IOMMU`, 保证先恢复已插块位图再恢复 IOMMU 映射 (`qemu/hw/virtio/virtio-iommu.c:1621-1695`, `qemu/include/migration/vmstate.h:174-176`, `qemu/system/memory.c:2069-2071`).
  - **统一抽象方式**: QEMU 用"每设备独立 `AddressSpace` + 同一套 `MemoryListener` 分派 RAM / `RamDiscardManager` / `IOMMUMemoryRegion` 三条分支"统一两种模式, 但也因此暴露出组合漏洞: 当 vIOMMU 启用时 VFIO 只监听 `IOMMUMemoryRegion` 而未注册 `RamDiscardListener`, 导致 guest 先 IOMMU map 再 `virtio-mem` unplug 时 VFIO 不会自动 unmap, 只能靠 `RLIMIT_MEMLOCK` 兜底 (`qemu/hw/vfio/listener.c:99-125`).
- 证据:
  - `qemu/system/physmem.c:4392-4494`; `qemu/hw/vfio/container-legacy.c:47-69`; `qemu/hw/vfio/iommufd.c:579-585`
  - `qemu/include/system/ram-discard-manager.h:27-298`; `qemu/system/ram-discard-manager.c:168-591`; `qemu/system/ram-block-attributes.c:17-60`
  - `qemu/hw/vfio/listener.c:99-253`, `255-352`, `490-767`
  - `qemu/hw/virtio/virtio-iommu.c:81-130`, `407-472`, `797-900`, `1621-1695`
  - `qemu/system/memory.c:2041-2091`; `qemu/include/migration/vmstate.h:174-176`
- 对我们的含义:
  - 支持 H5: `virtio-iommu` 映射表是 guest 驱动的独立状态 (有独立的 domain/mapping 数据结构与快照恢复顺序要求: 先内存图与 populated 状态, 再 vIOMMU 映射表).
  - 无 vIOMMU 时 VFIO 需按 `virtio-mem` 块粒度逐块 `dma_map` 以便单块 `dma_unmap`, 设计上要显式跟踪 DMA 映射数上限 (Linux `dma_entry_limit`) 并允许增大块粒度.
  - QEMU 的"vIOMMU + virtio-mem 恶意 guest 悬空 pin"漏洞给我们关键警示: 若要严格维护不变量 I7, 在有 vIOMMU 时要么在 `virtio-mem` unplug 路径检查并拒绝/同步吊销引用该 GPA 的 vIOMMU 映射, 要么在形式化不变量中显式界定该场景的信任边界.

## Q9 脏页跟踪
- 做法:
  - **多源并集汇总架构**:
    - 统一汇总点在 `ram_list.dirty_memory[DIRTY_MEMORY_MIGRATION]` (按 `DIRTY_MEMORY_BLOCK_SIZE` 分块, RCU 可增长不可缩减), 再在同步点经 `qatomic_xchg(..., 0)` 原子并入每 `RAMBlock` 的 `rb->bmap` (`qemu/include/system/ramlist.h:12-49`, `qemu/system/physmem.c:2107-2145`, `qemu/migration/ram.c:1004-1077`).
    - **来源 1 (KVM dirty bitmap)**: `kvm_log_start` 置 `KVM_MEM_LOG_DIRTY_PAGES`; 优先启用 `KVM_CAP_MANUAL_DIRTY_LOG_PROTECT2` (`MANUAL_PROTECT_ENABLE | INITIALLY_SET`), 使 `KVM_GET_DIRTY_LOG` 仅读取不立刻重写保护, 转而由 `rb->clear_bmap` (每 bit 对应 `1 << clear_bmap_shift`, >=64 页) 推迟到真正发送该 chunk 前调用 `memory_region_clear_dirty_bitmap` -> `KVM_CLEAR_DIRTY_LOG` 重保护 (`qemu/accel/kvm/kvm-all.c:861-893`, `945-963`, `1174-1371`, `2772-2789`; `qemu/migration/ram.c:820-925`, `1046-1057`).
    - **来源 2 (KVM dirty ring)**: 启用 `KVM_CAP_DIRTY_LOG_RING[_ACQ_REL]` + 可选 `WITH_BITMAP` 备胎位图 (用于设备/非 vCPU 写如 KVM APIC); 后台 `kvm-reaper` 线程每秒 (加 BQL 和 `kvm_slots_lock`) 扫描每 vCPU ring, `load_acquire` 读 `KVM_DIRTY_GFN_F_DIRTY` 标入 `KVMSlot.dirty_bmap`, `store_release` 置 `RESET` 并 `KVM_RESET_DIRTY_RINGS` 重保护; 注意**必须持 `kvm_slots_lock` 直到 `RESET` 完成**以免并发迁移线程读到未重保护页导致静默丢写; `kvm_log_sync_global` 先同步 kick 全部 vCPU (`kvm_cpu_synchronize_kick_all`) 刷出硬件 PML 缓冲再 reap, 并在 `last_stage` 时额外拉取 backup bitmap (`qemu/accel/kvm/kvm-all.c:966-1161`, `1773-1878`, `1985-2015`, `2759-2771`).
    - **来源 3 (VMM 用户态写入)**: `flatview_write_continue_step` 写 RAM 后调 `invalidate_and_set_dirty`; `address_space_unmap` (当 `is_write`) 与 `address_space_cache_invalidate` 同样调用 `invalidate_and_set_dirty` -> `physical_memory_set_dirty_range` 原子置位 `ram_list.dirty_memory` (`qemu/system/physmem.c:3132-3156`, `3327-3328`, `3835-3837`, `3931-3939`).
    - **来源 4 (vhost / VFIO 设备侧)**: `vhost` 注册 `log_sync` 将共享脏页日志经 `vhost_sync_dirty_bitmap` 合入 `dirty_memory`; VFIO 注册 `log_global_start/stop` (设备级 `VFIO_DEVICE_FEATURE_DMA_LOGGING_START` 按 32-bit/64-bit/PCI64 三段区间开启, 或容器级 IOMMU tracking) 与 `log_sync`, 通过 `vfio_sync_dirty_bitmap` (区分普通 RAM / `RamDiscardManager` 已插段 / `IOMMUMemoryRegion` 重放) 查询并合入 (`qemu/hw/virtio/vhost.c:323-340`, `1833-1835`; `qemu/hw/vfio/listener.c:806-1250`).
  - **开启/关闭边界与并发写完整性**:
    - **开启边界**: `ram_init_bitmaps` 先将所有 `rb->bmap` **初始化全 1** (保证首轮全量发送, 覆盖开启前写入), 再调用 `memory_global_dirty_log_start(GLOBAL_DIRTY_MIGRATION)` (触发 `log_global_start` + `FlatView` 重渲染置 `dirty_log_mask` -> 各 listener `log_start`), 随即做一次 `migration_bitmap_sync_precopy(false)` 清掉初始假脏状态并同步状态 (`qemu/migration/ram.c:2906-2960`; `qemu/system/memory.c:2812-2845`).
    - **关闭边界**: `memory_global_dirty_log_stop` 在 VM 处于停机状态 (`!runstate_is_running()`) 时**推迟关闭** (`postponed_stop_flags`), 直到 VM 恢复运行才真正发 `log_stop` / `log_global_stop`, 避免停机阶段无谓拆大页/改 slot 或在恢复迁移时重复开闭 (`qemu/system/memory.c:2847-2906`).
    - **最终停机同步**: 停住全部 vCPU 后由 `ram_state_pending(..., final=true)` 调 `migration_bitmap_sync_precopy(true)` 做 `last_stage` 同步 (含 dirty ring 同步 kick + backup bitmap + 全部 listener `log_sync`), 再由 `ram_save_complete` 发完剩余脏页 (`qemu/migration/ram.c:3428-3533`).
    - **跳过未插/已丢弃页**: 初始化同步后 `migration_bitmap_clear_discarded_pages` 遍历 `RamDiscardManager` 的 discarded 区间清除 `rb->bmap` 与远端 `clear_bmap` (防止读未插页意外分配宿主内存或传输垃圾); 注释明言该结果依赖"迁移期间 `virtio-mem` 冻结不改位图"; free page hinting 通过 `qemu_guest_free_page_hint` 在持 `bitmap_mutex` 下同时清 `rb->bmap` 和 `clear_bmap` (`qemu/migration/ram.c:927-1001`, `2955-2960`, `3014-3059`).
  - **迁移期间冻结布局的位置**: QEMU **没有在内存子系统统一强制冻结**, 而是分散在各处守卫:
    - `qdev-monitor.c`: `device_add` / `device_del` 直接检查 `if (migration_is_running())` 拒绝热插拔 (`qemu/system/qdev-monitor.c:711-714`, `935-938`).
    - `virtio-mem.c`: `virtio_mem_is_busy()` 检查 `migration_is_running() || migration_in_incoming_postcopy()` 返回 `VIRTIO_MEM_RESP_BUSY` (`qemu/hw/virtio/virtio-mem.c:197-210`, `469-471`).
    - **缺口**: Guest 发起的 PCI BAR 重映射/禁用并未在迁移期间被禁止, 导致 `kvm_set_phys_mem` 删除带脏页跟踪的 slot 时存在已知竞态 (见痛点).
- 证据:
  - `qemu/include/system/ramlist.h:12-49`; `qemu/system/physmem.c:1009-1058`, `1209-1311`, `3132-3156`, `3327-3328`, `3835-3837`
  - `qemu/system/memory.c:2124-2209`, `2812-2906`
  - `qemu/accel/kvm/kvm-all.c:861-1371`, `1690-1714`, `1773-2031`, `2750-2790`
  - `qemu/migration/ram.c:820-1077`, `1198-1257`, `2906-2961`, `3014-3059`, `3428-3535`
  - `qemu/hw/virtio/vhost.c:323-340`; `qemu/hw/vfio/listener.c:806-1250`
  - `qemu/system/qdev-monitor.c:711-714`, `935-938`; `qemu/hw/virtio/virtio-mem.c:197-210`
- 对我们的含义:
  - 完整性核心链条清晰: "初始全 1 -> 先开全部源跟踪 (且重保护必须在读页前完成, 对应 `KVM_CLEAR_DIRTY_LOG` 必须在发送 chunk 前) -> 用户态写入统一经过带 dirty hook 的写入口 -> 停机后做最终全源同步 (dirty ring 需同步 kick 刷 PML)".
  - 冻结布局调整应提升到我们内存状态机的**纯决策层不变量** (例如进入 `DirtyTracking` 状态后决策层拒绝所有拓扑/populated 变更命令), 而不是像 QEMU 那样散落在 `qdev-monitor`/`virtio-mem` 且漏掉 guest BAR 移动.

## 已知缺陷与痛点
- **删除正在跟踪脏页的 KVM memslot 会丢脏页** (`qemu/accel/kvm/kvm-all.c:1691-1703`): 代码注释直承两处无法避免的竞态 — (1) 脏位可能滞留在硬件 PML 缓冲中未刷出, (2) 收集完脏位后, 真正 `KVM_SET_USER_MEMORY_REGION` 删除前 vCPU 仍可继续写该页 ("Not easy. Let's cross the fingers until it's fixed."). 根因正是允许迁移期间删除 memslot 且删槽同步未先暂停 vCPU.
- **`MemoryListener` 回调无事务回滚能力**:
  - 运行时 VFIO `dma_map` 失败直接 `hw_error` 杀 VM (`qemu/hw/vfio/listener.c:653-660`);
  - KVM `kvm_alloc_slot` 槽耗尽, `kvm_set_phys_mem` 或 `kvm_log_start`/`clear` ioctl 失败直接 `abort()` (`qemu/accel/kvm/kvm-all.c:317-318`, `873-875`, `1722-1725`, `1750-1754`, `2025-2030`);
  - `listener_add_address_space` 在迁移期触发 `log_global_start` 传 `&error_abort` (`qemu/system/memory.c:2920-2929`).
- **VFIO + vIOMMU + `virtio-mem` 破坏固定不变量 I7** (`qemu/hw/vfio/listener.c:105-123`): VFIO 在 vIOMMU 模式下未监听 `RamDiscardManager`, 恶意 guest 可先映射进 IOMMU 再通过 `virtio-mem` 拔块, 导致页面继续被 VFIO 固定且重插后 QEMU 与 VFIO 看到不同物理页.
- **`vfio_sync_ram_discard_listener_dirty_bitmap` 实存传参 bug** (`qemu/hw/vfio/listener.c:1159`, `1187-1189`): 将 `&vrdl` (`VFIORamDiscardListener **`) 传给期待 `VFIORamDiscardListener *` 的 `vfio_ram_discard_query_dirty_bitmap`.
- **QOM `owner` 间接引用生命周期陷阱** (`qemu/docs/devel/memory.rst:168-194`): `MemoryRegion` 没有独立引用计数, 若对非 container/alias 的叶子 MR 调用 `object_unparent()`, 在途 `address_space_map` 持有的 `owner` 引用将永久泄漏; 而 `vfio_subregion_unmap` 仍直接 `munmap` 后调用 `object_unparent` (`qemu/hw/vfio/region.c:300-303`).
- **`ram_block_discard_shared_range` 对 `MAP_PRIVATE` 文件映射具破坏性** (`qemu/system/physmem.c:4194-4210`): 对带 fd 的 private 映射仍直接 `fallocate(FALLOC_FL_PUNCH_HOLE)` 修改底层文件, 注释明言可能破坏共享同一文件的其他映射且无简单办法修复.
- **Balloon 面对大页的脆弱性** (`qemu/hw/virtio/virtio-balloon.c:108-127`): 仅用单个 `PartiallyBalloonedPage` 缓存当前正在凑整的宿主大页, guest 若交错上报不同大页的 4 KiB PFN 则直接丢弃进度, 导致无法回收; 且通过 `qemu_ram_block_from_host` 反查 `RAMBlock` (`XXX` 注释 `qemu/hw/virtio/virtio-balloon.c:93-95`, `158-160`).
- **KVM 脏页位图内核 ABI 对齐陷阱与 dirty ring 启动停顿** (`qemu/accel/kvm/kvm-all.c:918-935`, `2766-2770`): 32/64 位 `sizeof(long)` 差异的 `XXX bad kernel interface alert`; dirty ring 不能启用 `KVM_DIRTY_LOG_INITIALLY_SET` (`TODO` 指出开启迁移时全量写保护导致更高停顿).
- **PCI / VFIO 多个叠加与地址特判 workaround**:
  - `pci_bar_address` 靠特判地址 `0` 和 32-bit 回绕规避无窗口检查问题 (`TODO`/`XXX` `qemu/hw/pci/pci.c:1702-1748`);
  - `vfio_listener_skipped_section` 靠跳过 `bit 63` 规避 64-bit BAR sizing 产生的伪映射 (`TODO` `qemu/hw/vfio/listener.c:86-92`);
  - `pci_bridge_init_alias` 无法表达 `base=0, limit=2^64-1` (`TODO` `qemu/hw/pci/pci_bridge.c:157-159`);
  - `vhost_log_sync_range` 存在 `O(N^2)` 复杂度 (`FIXME` `qemu/hw/virtio/vhost.c:335`);
  - `vfio_listener_region_del` 假设单次大范围 `dma_unmap` 可清掉 IOMMU 拆碎页 (`FIXME` `qemu/hw/vfio/listener.c:694-699`).

## 对假设 H1-H5 的证据
- **H1 (按最大内存预留虚拟地址区间, 不 `munmap`, 靠 discard + memslot 变更回收)**: **支持** (带一处边界提醒).
  - 证据: QEMU 的 `RAM_RESIZEABLE` 路径 `qemu_ram_resize` 正是预留 `max_length` 虚拟地址区间永不 `munmap`, 仅改 `used_length` (`qemu/system/physmem.c:2018-2070`, `2170`, `2370`); `virtio-mem` 也是预留整个 `memdev` VA, 运行时插拔只做 `ram_block_discard_range` 与 alias memslot 激活/反激活, 无需 `munmap` (`qemu/hw/virtio/virtio-mem.c:473-523`). 同时 QEMU 的 RCU + `memory_region_ref` 复杂性与 `object_unparent` 泄漏陷阱 (`qemu/docs/devel/memory.rst:168-194`) 反面印证了消除 `munmap` 对降低并发协议复杂度的巨大收益.
  - 边界提醒: 对 VFIO BAR mmap (或非预留型外部设备映射), QEMU 在设备卸载/禁用时会 `munmap` (`qemu/hw/vfio/region.c:300-303`), 我们需明确 BAR mmap 不走 H1 还是如何保活.
- **H2 (不引入优先级叠加, 宿主放置不重叠 + guest BAR 用窗口约束与对称冲突排除)**: **支持**.
  - 证据: 逐一核实 QEMU x86 全部叠加源后, 绝大多数来自旧芯片组 (PCI prio `-1` 叠 RAM 下, PAM, SMRAM/TSEG/SMBASE, VGA, isa-bios, pflash, `qemu/hw/i386/pc.c:560`, `883`, `qemu/hw/pci-host/q35.c:585-675`, `qemu/hw/pci-host/pam.c:56`, `qemu/hw/i386/x86-bios.c:28`, `qemu/hw/i386/pc_sysfw.c:61`). 现代设备留下的 VFIO MSI-X 表在无 `CAP_MSIX_MAPPABLE` 时本身就是通过拆成 0/1/2 个非重叠 mmap 段实现 (`qemu/hw/vfio/pci.c:1585-1662`). 相反, QEMU 允许 BAR 自由叠加带来了 `bit 63` 伪映射特判 (`qemu/hw/vfio/listener.c:86-92`), 同优先级后写覆盖 (`qemu/system/memory.c:2506`) 和 sub-page BAR 降优先级 hack (`qemu/hw/vfio/pci.c:1364-1415`).
- **H3 (采用 vm-memory 0.18 作为访问层, 自有模型负责布局/事务/记录)**: **无关** (QEMU 为 C 代码库, 不使用 `vm-memory`).
- **H4 (slot ID 与 GPA 分配作为记录重放, 不在恢复时重算)**: **支持 (间接)**.
  - 证据: QEMU 的 `MemoryDevice` GPA 与 `virtio-mem` `addr`/`block_size`/`region_size` 在迁移时强制校验与源端完全一致 (`qemu/hw/virtio/virtio-mem.c:1198-1243`), 证明 GPA 布局必须重放一致; 而 QEMU 对 KVM slot ID 动态搜空槽 (`qemu/accel/kvm/kvm-all.c:283-319`), 在无 slot 级持久状态时可行, 但如果结合 `virtio-mem` `dynamic-memslots` 槽位数启发式决策 (`qemu/hw/mem/memory-device.c:113-171`), 目标端若 `KVM_CAP_NR_MEMSLOTS`/已用槽位变化就可能算成不同的 memslot 切分. 将 GPA 与 slot ID 都纳入记录重放能消除此类隐式漂移.
- **H5 (vIOMMU 映射表是 guest 驱动的独立状态, 不并入主内存图)**: **支持**.
  - 证据: QEMU 中 `virtio-iommu` 为每个设备维护独立 `AddressSpace` 和 `IOMMUMemoryRegion`, 其 `domains`/`mappings` (`GTree`) 是独立于 `system_memory` 的设备状态, 拥有独立的 `VMStateDescription` (`vmstate_virtio_iommu_device`), 且靠显式迁移优先级 (`MIG_PRI_VIRTIO_MEM` 先于 `MIG_PRI_IOMMU`) 保证恢复顺序 (`qemu/hw/virtio/virtio-iommu.c:407-472`, `1621-1695`, `qemu/include/migration/vmstate.h:174-176`).

## 问题清单之外的新发现
- **QEMU 11 已引入 CPR-transfer (经 fd 移交的热升级) 基础设施**: `qemu_ram_alloc_internal` 对 `RAM_SHARED` 匿名内存优先通过 `qemu_ram_get_shared_fd` 创建 `memfd` 并经 `cpr_save_fd`/`cpr_find_fd` 跨进程复用 fd (`qemu/system/physmem.c:2439-2530`), 并为不兼容的 `RAMBlock` (如非 shared 或 `guest_memfd`) 注册 `cpr_blocker` (`qemu/system/physmem.c:2243-2250`, `4500-4549`); VFIO 侧也有 `cpr_remap` 路径跳过重新 pin 直接复用已有映射 (`qemu/hw/vfio/listener.c:531-533`, `577-588`). 这直接呼应我们的 `fd handover` 目标: 要求所有需热升级移交的 RAM 后备统一由 `memfd`/文件 fd 承载并以 `MAP_SHARED` 映射.
- **`RamDiscardManager` 在 QEMU 11 已升级为多源 AND 聚合协议**: 不仅服务 `virtio-mem`, 还通过 `RamBlockAttributes` (`qemu/system/ram-block-attributes.c:17-120`) 统一表达了 `guest_memfd` 的 shared/private 页转换状态 (private 页在 shared 视图中被视为 discarded, 阻止 VFIO 映射 private 页). 这对我们"非目标但模型不得排斥 `guest_memfd`"很有启发: 把每个 RAM 区域的"可共享/有效页集"抽象为可组合的谓词/源接口, 将来容纳 `guest_memfd` 无需推翻 VFIO 监听架构.
- **VFIO BAR mmap 的 1 GiB 虚拟地址预对齐技巧**: `vfio_region_mmap` 通过先 `mmap(PROT_NONE, size + align)` 再裁剪前后冗余的方式把 BAR 虚拟地址对齐到 `MIN(pow2ceil(size), 1 GiB)` (`qemu/hw/vfio/region.c:383-415`), 配合 Linux huge pfnmap (PMD/PUD) 显著减少大 BAR 的 EPT 页表开销, 值得在我们的 VFIO 外壳实现阶段参考.
- **VFIO 设备侧脏页跟踪的三段区间压缩**: `vfio_dirty_tracking_update_range` 将整个 IOVA 空间压缩为 `32-bit RAM`, `64-bit RAM`, `PCI64 BAR` 最多 3 段区间下发硬件 (`qemu/hw/vfio/listener.c:806-846`, `951-976`), 避免 AMD 1T 空洞或高位 PCI64 空洞撑爆网卡硬件脏页跟踪范围限制.
- **迁移前早期状态传递 (`early_migration`)**: `virtio-mem` 在 RAM 传输开始**之前**先迁移 `size` 与 `bitmap` (`vmstate_virtio_mem_device_early`, `qemu/hw/virtio/virtio-mem.c:1285-1309`), 让目标端先按位图 prealloc 已插块并激活 `dynamic-memslots`, 避免目标端在接收 RAM 阶段无谓分配或错配槽位. 这同样适用于我们的快照/迁移恢复顺序设计 (Q10).

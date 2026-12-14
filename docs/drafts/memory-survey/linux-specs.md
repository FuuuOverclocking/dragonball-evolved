# Linux 内核与规范 (PCIe 7.1 / Virtio 1.4 / ACPI 6.5) 内存设施调研

> 状态: M0 原始调研报告, 由研究子代理生成, 引用未全部人工核对.

## 概览
- 本调研覆盖 Linux 7.4-rc5 (`linux/Makefile:2-5`) 中 KVM, VFIO/IOMMUFD, mm 回收/固定, virtio-mem/balloon, ACPI 内存热插拔内核实现与文档, 以及 PCIe Base 7.1, Virtio 1.4, ACPI 6.5 三份外部规范.
- **内核核心对象与所有权**:
  - KVM: `struct kvm` 持有双缓冲 `kvm_memslots[as_id]` (由 `slots_lock` / `slots_arch_lock` 写保护, `kvm->srcu` 读保护) 及 `mmu_notifier` (`linux/virt/kvm/kvm_main.c:729-777,1626-1682`), 宿主页面所有权仍在 VMM 进程的 VMA/fd 中; `guest_memfd` 反向持有 `kvm` 引用, 专责机密/私有内存 (`linux/virt/kvm/kvm_main.c:2153-2160`).
  - VFIO / IOMMUFD: 旧式 `vfio_iommu_type1` 以 container 持有 `vfio_dma` RB-tree 并通过 `pin_user_pages_remote(..., FOLL_LONGTERM)` 长期固定物理页 (`linux/drivers/vfio/vfio_iommu_type1.c:598`); 新式 `iommufd` 将 IOVA 映射抽象为 `IOMMUFD_OBJ_IOAS` (`io_pagetable` + `iopt_area` + `iopt_pages`) 与 `IOMMUFD_OBJ_HWPT_PAGING/NESTED` (`linux/Documentation/userspace-api/iommufd.rst:35-65,303-328`), 均不注册 `mmu_notifier`.
- **跨层数据流**: VMM 通过 `KVM_SET_USER_MEMORY_REGION(2)` 发布 GPA->HVA memslot 投影, 通过 `VFIO_IOMMU_MAP_DMA` 或 `IOMMU_IOAS_MAP(_FILE)` 建立 IOVA->HPA 硬件 IOMMU 映射; guest 侧通过 PCIe BAR/桥窗口, Virtio (`virtio-mem`/`balloon`/`pmem`/`iommu`) 和 ACPI (`PNP0C80`) 协议异步消费或退还内存.
- 关键硬约束集中在三处: KVM 无换后备的原子 memslot 替换; VFIO/IOMMUFD 长期固定且禁止拆分 unmap, 对固定页执行 `madvise` 会造成静默 CPU/DMA 分裂; guest 侧回收 (virtio-mem/balloon/ACPI `_EJ0`) 均可能失败或无限期停滞.

## Q2 地址空间组合 (规范核实项)
- 做法:
  - **BAR 重叠**: PCIe Base 7.1 要求系统软件在引导前构造一致的地址映射, 未规定两个冲突 BAR 之间的硬件解码优先级; 凡明文提及重叠的条款均将其定义为非法配置或安全威胁:
    - Section 7.5.1.2.1 原文: "System software must build a consistent address map before booting the machine to an operating system... After determining this information, system software can map the Functions into reasonable locations" (`specs-pdf-to-txt/NCB-PCI_Express_Base_7.1.txt:66404-66406`).
    - Section 6.23 (Enhanced Allocation) 原文: "system software must ensure that the ranges actually assigned are non-overlapping" / "Any resource allocated using EA must not overlap with any other resource allocated using EA" (`specs-pdf-to-txt/NCB-PCI_Express_Base_7.1.txt:56150-56151,56187`).
    - Section 7.5.1.2.4 (Expansion ROM BAR) 指出 ROM BAR 可与其他 BAR 共享地址解码器, 启用 ROM 时不得同时访问其他 BAR (`specs-pdf-to-txt/NCB-PCI_Express_Base_7.1.txt:66749-66753`).
    - Section 11.3.8 (TDISP `LOCK_INTERFACE_REQUEST`) 将 PF BAR 互相重叠, ROM BAR 与 BAR 重叠, VF BAR 与其他 BAR 重叠均列为设备必须拒绝的配置错误 ("The device must fail the request if any of the following errors are detected: ... Device PF BARs configured with overlapping addresses ... VF BARs are configured with address overlapping another VF BAR, a PF BAR or Expansion ROM BAR") (`specs-pdf-to-txt/NCB-PCI_Express_Base_7.1.txt:107016,107032-107037`); Section 11.6.3 指出利用重叠 MMIO 的解码优先级重定向事务属于攻击面 (`specs-pdf-to-txt/NCB-PCI_Express_Base_7.1.txt:109215-109216`).
    - 未找到 PCIe 7.1 中要求设备或桥对互相冲突 BAR 采用 "先到先得" 或 "后写覆盖" 的条款.
  - **窗口外 BAR 与解码使能**:
    - Section 7.5.1.3.8 / 7.5.1.3.9 定义 Type 1 桥的 Memory Base/Limit 与 64-bit Memory Base/Limit (1 MiB 对齐, `Limit < Base` 关闭窗口) 决定是否向下游转发内存事务 (`specs-pdf-to-txt/NCB-PCI_Express_Base_7.1.txt:67149-67161,67173-67197`).
    - Section 6.2.8.1 原文: "If a Request does not address a space mapped to either the Bridge's internal space, or to the egress side of the Bridge, the Request is terminated at the ingress side as an Unsupported Request" (`specs-pdf-to-txt/NCB-PCI_Express_Base_7.1.txt:48702-48703`).
    - Section 7.5.1.1.3 (Command Register) 规定当 `Memory Space Enable` (bit 1) 或 `I/O Space Enable` (bit 0) 为 0 时, 所有收到的对应空间访问都必须作为 Unsupported Request (UR) 处理 (`specs-pdf-to-txt/NCB-PCI_Express_Base_7.1.txt:65825-65838`).
  - **无人解码访问的读写结果 (UR -> 全 1 / 丢弃)**:
    - Section 2.3.1 原文: 未被任何 Function 认领的请求 (等效于传统 PCI Master Abort) 必须作为 Unsupported Request (UR) 处理; 若请求需要 Completion (所有 Read, I/O Write, Config Write 等 Non-Posted 请求), 必须返回 Completion Status = UR (`specs-pdf-to-txt/NCB-PCI_Express_Base_7.1.txt:16008-16013,16040-16056,15129,15194`).
    - **读访问**: Section 2.3.2 原文: "When a Completion for a Read, AtomicOp, or DMWr Request is received with a Completion Status other than Successful Completion: No data is included with the Completion (The Cpl (or CplLk) encoding is used instead of CplD (CplDLk))" (`specs-pdf-to-txt/NCB-PCI_Express_Base_7.1.txt:16836-16839`). 协议将 UR Completion 的处理委托给 Requester 特定机制 (Section 6.2.3.2.5, `47683-47691`), 并在两处 Implementation Note 中明确平台/RC 合成全 1 的惯例:
      - Section 2.3.2 Implementation Note: "A Root Complex intended for use with software that depends on a read-data value of all 1's must synthesize this value when UR Completion Status is returned for a Configuration Read Request" (`specs-pdf-to-txt/NCB-PCI_Express_Base_7.1.txt:16852-16857`).
      - Section 6.2.11 Implementation Note "DATA VALUE OF ALL 1'S": "Many platforms, including those supporting RP Extensions for DPC, can return a data value of all 1's to software when an error is associated with a PCI Express Configuration, I/O, or Memory Read Request... assuming the RP synthesizes an all 1's return value for PIO reads that return UR Completions. The all 1's synthesis would need to occur for PIO reads that target Configuration Space, Memory Space, and perhaps I/O Space" (`specs-pdf-to-txt/NCB-PCI_Express_Base_7.1.txt:48865-48872,48892-48895`).
    - **写访问**: Memory Write 是 Posted Request (`15129,17895`), 触发 UR 时不返回 Completion (数据被静默丢弃, 仅按需记录/上报错误状态, Section 6.2.7 Implementation Note, `specs-pdf-to-txt/NCB-PCI_Express_Base_7.1.txt:48654-48659`).
  - **BAR 内 MSI-X 表隔离**: Section 7.7.2 原文规定若同一 BAR 同时映射 MSI-X Table/PBA 与其他 CSR, 非 MSI-X 寄存器不得与 MSI-X 结构共享任何自然对齐的 4 KiB 页 ("must not share any naturally aligned 4-KB address range with one where either MSI-X structure resides", `specs-pdf-to-txt/NCB-PCI_Express_Base_7.1.txt:71995-72001`), 专门用于允许软件按 4 KiB 页切分映射属性.
  - **KVM memslot 不重叠要求**: KVM 强制同一地址空间内 memslot 不可重叠, 否则 `KVM_SET_USER_MEMORY_REGION(2)` 返回 `-EEXIST` (`linux/Documentation/virt/kvm/api.rst:1398`, `linux/virt/kvm/kvm_main.c:2017-2028,2128-2130`).
- 证据: `specs-pdf-to-txt/NCB-PCI_Express_Base_7.1.txt:15129,15194,16008-16013,16040-16056,16836-16857,47683-47691,48654-48659,48702-48703,48865-48895,56150-56151,56187,65825-65838,66404-66406,66749-66753,67149-67197,71995-72001,107016,107032-107037,109215-109216`; `linux/Documentation/virt/kvm/api.rst:1398`; `linux/virt/kvm/kvm_main.c:2017-2028,2128-2130`.
- 对我们的含义:
  - 推断: 我们的 "窗口约束 + 冲突 BAR 对称排除" 策略完全合规: PCIe 7.1 既未赋予冲突 BAR 任何优先级, 又规定窗口外访问在桥侧终结为 UR; 未解码地址按 RC 惯例读返回全 1, 写静默忽略.
  - 推断: 由于 host bridge 窗口与宿主放置区域 (RAM/固件/固定 MMIO) 构造上不相交, 且解码出的 BAR 集合两两互斥, 仅把以宿主内存为后备的解码 BAR (含按 4 KiB 拆分剔除 MSI-X 页后的 VFIO BAR 段, 合乎 7.7.2 条款) 投影到 KVM memslot 视图, 足以从构造上满足 KVM `-EEXIST` 约束及不变量 I1/I8.

## Q5 视图发布与回收 (KVM 侧)
- 做法:
  - **锁序与双缓冲 SRCU**: memslot 修改由 `kvm->slots_lock` 串行化 (`linux/virt/kvm/kvm_main.c:2191`), 内部获取 `kvm->slots_arch_lock` (`kvm_main.c:1934`). `kvm->srcu` 保护活跃 `kvm->memslots[as_id]` 与 `kvm->buses` (`linux/Documentation/virt/kvm/locking.rst:277-287`). `synchronize_srcu` 在持有 `slots_lock` 时调用, 故 SRCU 读临界区内绝不可获取 `slots_lock`, 但可获取 `slots_arch_lock` (后者在 `synchronize_srcu_expedited` 前释放, `locking.rst:40-51`, `kvm_main.c:1653-1660`).
  - **vCPU 运行态与 SRCU**: x86 vCPU 在进入 guest mode 前释放 `kvm->srcu` 读锁, VM-exit 后重新获取 (`linux/arch/x86/kvm/x86.c:8355,8554`). 因此 `synchronize_srcu_expedited(&kvm->srcu)` 不被 guest 内长时间执行阻塞, 仅等待在途内核态 exit/ioctl 处理者退出读临界区.
  - **与 `mmu_notifier` 的同步**: `kvm_swap_active_memslots()` 在 `rcu_assign_pointer` 前自旋/睡眠等待 `kvm->mn_active_invalidate_count == 0`, 保证成对的 `invalidate_range_start`/`end` 看到同一份 memslots (`locking.rst:25-29`, `kvm_main.c:752-754,1636-1651`).
  - **DELETE 与 MOVE 的两阶段 `KVM_MEMSLOT_INVALID` 协议**:
    - Phase 1 (`kvm_invalidate_memslot`, `kvm_main.c:1824-1864`): 复制 `old` 并置位 `KVM_MEMSLOT_INVALID` (`include/linux/kvm_host.h:61`), 交换活跃表并执行第 1 次 `synchronize_srcu_expedited`, 再调用 `kvm_arch_flush_shadow_memslot()` (`arch/x86/kvm/mmu/mmu.c:7710-7742`) 在 `mmu_lock` 写锁下清掉该 slot (或全部, 见 `KVM_X86_QUIRK_SLOT_ZAP_ALL`) 的 SPTE 并同步刷新远程 TLB (IPI 踢出运行中 vCPU).
    - Phase 2 (`kvm_delete_memslot` / `kvm_move_memslot`, `kvm_main.c:1874-1897`): 安装 NULL 或新 slot, 执行第 2 次 `synchronize_srcu_expedited` 并递增 generation, `kvm_arch_memslots_updated()` 视情况失效 MMIO SPTE 并 kick 全部 vCPU (`x86.c:10265-10279`).
  - **运行中 vCPU 在 DELETE / MOVE 期间访问该 GPA 观察到什么**:
    - **Phase 1 到 Phase 2 之间 (`KVM_MEMSLOT_INVALID` 活跃)**:
      - 常规 TDP/shadow 页故障 (`arch/x86/kvm/mmu/mmu.c:4794-4799`): 命中 `KVM_MEMSLOT_INVALID` 返回 `RET_PF_RETRY` (对 `KVM_PRE_FAULT_MEMORY` 返回 `-EAGAIN`), vCPU 原地重试而不产生虚假 MMIO exit.
      - **但指令模拟路径是例外**: 若访问走 KVM x86 指令模拟器 (`emulator_read_write_onepage` -> `ops->read_write_guest`), `__gfn_to_hva_many()` 对 `KVM_MEMSLOT_INVALID` 返回 `KVM_HVA_ERR_BAD` (`kvm_main.c:2813-2814`), 模拟器将其兜底转为 **MMIO exit** (`arch/x86/kvm/x86.c:5146-5188`)!
    - **Phase 2 完成后 (DELETE 已完成) 或 DELETE+CREATE 间隙, 或 MOVE 期间访问目标新 GPA**:
      - 查找返回 `!slot`, 走 `kvm_handle_noslot_fault()` (`mmu.c:4784-4785,3644-3681`), 触发指令模拟并向用户态抛出 **`KVM_EXIT_MMIO`** (或命中内核态 MMIO 设备).
    - **仅变更宿主后备页 (`madvise`/`mmap`) 而不删 memslot**: KVM 注册 `mmu_notifier` (`kvm_main.c:729-777`), `madvise` 丢弃页面时自动触发 `kvm_mmu_unmap_gfn_range` 清 SPTE 并刷 TLB (`api.rst:1414-1417`), 下次 guest 访问重新 fault 新页 (匿名/memfd 为零页), 不会产生 MMIO exit.
- 证据: `linux/Documentation/virt/kvm/locking.rst:25-51,277-297`; `linux/Documentation/virt/kvm/api.rst:1414-1417,8740-8748`; `linux/virt/kvm/kvm_main.c:729-777,1626-1682,1824-2015,2191,2810-2823`; `linux/arch/x86/kvm/mmu/mmu.c:3644-3681,4784-4799,7710-7742`; `linux/arch/x86/kvm/x86.c:5145-5189,8355,8554,10265-10279`.
- 对我们的含义:
  - 推断: KVM 自身的 SRCU + `KVM_MEMSLOT_INVALID` 仅保护单个 `DELETE`/`MOVE` ioctl 内部的常规页故障不误报 MMIO, 无法掩盖 (1) `DELETE` + `CREATE` 两步替换间隙的 `KVM_EXIT_MMIO`, (2) 指令模拟器路径的 `KVM_MEMSLOT_INVALID` -> MMIO 回退, (3) `MOVE` 期间访问目标 GPA 的 `KVM_EXIT_MMIO`.
  - 推断: 若必须做 "先删后建" 的 memslot 替换 (如换后备或 resize), 要么在外壳层 quiesce/抑制 vCPU, 要么遵循 I4 在 guest 确认不再访问该 GPA 后再变更; 若仅回收页且无 VFIO 固定, 保留 HVA/memslot 并走 `madvise` (经 `mmu_notifier` 自动同步 EPT) 可完全避开 memslot 间隙与 `SLOT_ZAP_ALL` 抖动.

## Q6 KVM memslot 策略
- 做法:
  - **`KVM_SET_USER_MEMORY_REGION` / `REGION2` 完整语义**:
    - 仅支持四类操作 (`kvm_main.c:2089-2126`): `CREATE` (旧 slot 不存在且 `memory_size > 0`), `DELETE` (`memory_size == 0`, 若旧 slot 不存在则返回 `-EINVAL`), `MOVE` (仅 `guest_phys_addr` 变化, 可同时改 `KVM_MEM_LOG_DIRTY_PAGES`), `FLAGS_ONLY` (仅 `KVM_MEM_LOG_DIRTY_PAGES` 变化).
    - **不存在带不同后备的原子替换**: 修改现有 slot 时, 若 `userspace_addr` 变化, `npages` (大小) 变化, 或 `KVM_MEM_READONLY` / `KVM_MEM_GUEST_MEMFD` 标志变化, 内核一律返回 `-EINVAL` (`linux/virt/kvm/kvm_main.c:2112-2118`, `linux/Documentation/virt/kvm/api.rst:1407-1409`). 因此改大小, 换 HVA 后备, 或切换 `READONLY` 只能分两步 `DELETE` + `CREATE`.
    - `CREATE`/`MOVE` 校验: GPA/HVA/size 必须页对齐, HVA 不能带地址标签且通过 `access_ok`, 无溢出, 同地址空间内与其它 slot 重叠返回 `-EEXIST` (`kvm_main.c:2051-2069,2128-2130`), 且目标 GPA 上界不能超过 `kvm_mmu_max_gfn()` (`x86.c:10294-10298`). 此外挂载外部 page tracker (如 KVMGT) 时禁止 `MOVE` (`x86.c:10290-10291`).
  - **数量与容量上限**:
    - `KVM_CAP_NR_MEMSLOTS` 返回 `KVM_USER_MEM_SLOTS = SHRT_MAX - KVM_INTERNAL_MEM_SLOTS` (`include/linux/kvm_host.h:714-715`, `kvm_main.c:5013-5014`). x86 上 `KVM_INTERNAL_MEM_SLOTS = 3` (`arch/x86/include/asm/kvm_host.h:78`), 故 Linux 7.4 上限为 **32764** 个用户 memslot (注: 老内核为 509, 运行时必须查询 `KVM_CAP_NR_MEMSLOTS`).
    - 单 slot 最大页数 `KVM_MEM_MAX_NR_PAGES = (1UL << 31) - 1` (4 KiB 页下约 8 TiB - 4 KiB), 受 dirty bitmap 的 `unsigned int` 索引限制 (`include/linux/kvm_host.h:579`, `kvm_main.c:2072-2079`). 全部 memslot 总页数 `kvm->nr_memslot_pages` 不能溢出 `unsigned long` (`kvm_main.c:2109-2110`).
  - **多地址空间 (`KVM_CAP_MULTI_ADDRESS_SPACE`)**:
    - `slot` 字段低 16 位为 slot ID, 高 16 位为 `as_id`; 不同地址空间的 slot 互不影响, 重叠检查仅在各自 `as_id` 内执行 (`api.rst:1400-1405`, `kvm_main.c:2047-2048,2081`).
    - x86 开启 `CONFIG_KVM_SMM` 时提供 2 个地址空间 (`as_id=0` 常规, `as_id=1` SMM), 但带私有内存 (CoCo/TDX) 的 VM 仅支持 1 个 (`as_id=0`) (`arch/x86/include/asm/kvm_host.h:1894-1897`, `api.rst:1434`).
  - **大页对齐约束**:
    - `api.rst:1422-1424` 建议 `guest_phys_addr` 与 `userspace_addr` 低 21 位一致以允许 2 MiB 大页.
    - x86 实际规则更严 (`arch/x86/kvm/x86.c:10215-10244`): 对每个大页级别 (2 MiB / 1 GiB), 若 `(base_gfn ^ (userspace_addr >> PAGE_SHIFT)) & (pages_per_hpage - 1) != 0`, 则**整个 slot** 的该级大页全部被置 `disallow_lpage = 1` 禁用; 若仅起止边界未对齐到大页, 仅首尾两个 lpage 被禁用.
  - **按 slot 的脏页日志**: `KVM_MEM_LOG_DIRTY_PAGES` 标志按 memslot 粒度开关; `KVM_GET_DIRTY_LOG` / `KVM_CLEAR_DIRTY_LOG` 均按 `(as_id << 16) | slot_id` 索引 (`api.rst:367,1426-1428,5078`).
  - **`guest_memfd` 与内存属性对模型的约束**:
    - `KVM_CREATE_GUEST_MEMFD` 创建绑定到 VM 的私有内存文件, 支持 `PUNCH_HOLE`, 不可 resize; 可选 `GUEST_MEMFD_FLAG_MMAP` / `GUEST_MEMFD_FLAG_INIT_SHARED` (`api.rst:6476-6525`).
    - 通过 `KVM_SET_USER_MEMORY_REGION2` + `KVM_MEM_GUEST_MEMFD` 绑定 `[guest_memfd_offset, +memory_size]`, 同一 `guest_memfd` 内不同 memslot 绑定的区间**不可重叠** (即单页最多绑定一个 memslot, 禁止别名) (`api.rst:6372-6377,6503-6506`).
    - `KVM_MEM_GUEST_MEMFD` slot **不可修改或移动**, 只能删除 (`kvm_main.c:1756-1759,2112-2114`), 且当前**不兼容 `KVM_MEM_LOG_DIRTY_PAGES` 和 `KVM_MEM_READONLY`** (`kvm_main.c:1607-1618`).
    - 私有/共享状态通过 `KVM_SET_MEMORY_ATTRIBUTES` (旧, per-VM, 已标记 deprecated, `arch/x86/kvm/Kconfig:86-87`) 或 `KVM_SET_MEMORY_ATTRIBUTES2` (新, guest_memfd ioctl) 切换 `KVM_MEMORY_ATTRIBUTE_PRIVATE` (`api.rst:6436-6463,6716-6789`). 内核**没有 "get" API**, 用户态必须自行记录每页属性 (`api.rst:6458-6459`); 若页被长期引用 (例如 IOMMU 固定), 转私有会返回 `-EAGAIN` 并在 `error_offset` 指明冲突页 (`api.rst:6779-6787`).
- 证据: `linux/Documentation/virt/kvm/api.rst:1371-1435,6361-6527,6716-6789`; `linux/virt/kvm/kvm_main.c:1599-1624,1754-1777,2017-2166,5008-5014`; `linux/include/linux/kvm_host.h:579,714-715`; `linux/arch/x86/include/asm/kvm_host.h:78,1894-1897`; `linux/arch/x86/kvm/x86.c:10196-10263,10281-10309`; `linux/arch/x86/kvm/Kconfig:79-90`.
- 对我们的含义:
  - 推断: GPA 和 HVA 在规划阶段应尽量按 2 MiB (及条件允许时 1 GiB) 对齐且保持低 21/30 位一致, 避免整 slot 退化为 4 KiB 映射.
  - 推断: 由于 KVM 不支持原地 resize 或换后备, virtio-mem 若走 "按块拆动态 memslot" (依赖 `VIRTIO_MEM_F_UNPLUGGED_INACCESSIBLE`) 需规划 `KVM_CAP_NR_MEMSLOTS` 预算 (在 32764 上限下可行, 但兼容 509 老内核需控槽数或合并连续已插块) 且删除 slot 会受 `KVM_X86_QUIRK_SLOT_ZAP_ALL` 影响 (见痛点); 若走 "单 slot + 丢弃", 需注意它与未协商 `UNPLUGGED_INACCESSIBLE` 兼容但需配合 VFIO 按块映射.
  - 推断: 内存模型应把 "区域放置" 与 "后备对象" 及 "per-range 私有/共享属性 (纯数据记录)" 分离, 且避免为未来 `guest_memfd` 引入别名依赖, 这样后续接机密计算时不需要重写主模型.

## Q7 动态变化的种类与语义 (guest 侧协议)
- 做法:
  - **1) ACPI DIMM 热插 / 热拔 (`PNP0C80`)**:
    - 发起方: 宿主 (VMM). 热插前宿主使 RAM/memslot 就绪, 更新 `_STA` 为 present|enabled|functioning (`0x0F`, `specs/acpi-6.5/source/06_Device_Configuration.rst:4526-4540`, `linux/drivers/acpi/acpi_memhotplug.c:136-139`), 发 GPE 使 AML 执行 `Notify(dev, 0)` (Bus Check) 或 `Notify(dev, 1)` (Device Check) (`specs/acpi-6.5/source/05_ACPI_Software_Programming_Model.rst:16769-16773`, `06_Device_Configuration.rst:3890-3892`). guest 解析 `_CRS` (`QWordMemory`, `specs/acpi-6.5/source/09_ACPI_Defined_Devices_and_Device_Specific_Objects.rst:1816-1817,2029-2046`) 并调用 `__add_memory()` (`acpi_memhotplug.c:213-214`).
    - 热拔握手: 宿主触发 `Notify(dev, 3)` (Eject Request, `05_ACPI_Software_Programming_Model.rst:16778-16779`, `06_Device_Configuration.rst:3918-3924`). Linux guest 先调用 `_OST(0x03, 0x84)` (Ejection in progress, `linux/drivers/acpi/scan.c:499-500`), 尝试 offline 全部内存块 (`scan.c:394-401`), 成功后 detach 并 `__remove_memory()` (`scan.c:405`, `acpi_memhotplug.c:262`), 最后调用 **`_EJ0(1)`** (`scan.c:411`, `06_Device_Configuration.rst:4128-4133`); `_EJ0` 返回后 OSPM 再查 `_STA` 验证移除成功 (`06_Device_Configuration.rst:3944-3948,4130-4133`, `scan.c:421-430`).
    - 等待 guest 与失败语义: 热插时 guest 可能配置 `acpi_no_memhotplug` 忽略 (`acpi_memhotplug.c:341-354`), 或部分添加失败且 Linux 无回滚 (`acpi_memhotplug.c:200-202`). 热拔时若内存不可 offline (内核页/固定页), guest 返回 `-EBUSY`, 经 `_OST(0x03, 0x82)` 报告失败且**永不调用 `_EJ0`** (`scan.c:548-557`, `06_Device_Configuration.rst:4329-4330`); 规范还强调平台**不得依赖 `_OST`** 维持正确性 (`06_Device_Configuration.rst:4376`). 因此 **`_EJ0` 是唯一安全撤除 memslot/DMA 映射的同步点** (surprise removal 不保证数据完整性, `06_Device_Configuration.rst:3952-3956`).
  - **2) virtio-mem 块插拔 (Virtio 1.4 5.15 + Linux `virtio_mem.c`)**:
    - 发起方: 宿主修改 `requested_size` (及只增不减的 `usable_region_size`) 并发送配置变更通知, guest 异步发 `PLUG` / `UNPLUG` / `UNPLUG_ALL` / `STATE` 请求使 `plugged_size` 趋近 `requested_size` (`specs-pdf-to-txt/virtio-v1.4-cs01.txt:16199-16206,16287-16300,16330-16373`).
    - 未插内存访问语义 (核心分叉):
      - **未协商 `VIRTIO_MEM_F_UNPLUGGED_INACCESSIBLE`**: 设备**必须允许** guest CPU 读取 `usable_region_size` 内未插块 (用于简化 dump, 仅禁止写和 DMA 读, `virtio-v1.4-cs01.txt:16377-16383,16411-16413`).
      - **已协商 `VIRTIO_MEM_F_UNPLUGGED_INACCESSIBLE`**: 驱动**严禁**读取任何未插块 (`16384-16385`), 且若驱动不接受该特性, 设备可拒绝继续工作 (`16316`). Linux 驱动默认支持该特性 (`linux/drivers/virtio/virtio_mem.c:3131`).
    - 状态保持: 设备复位 (**device reset**) 期间设备**不得改变**已插/未插块状态及已插块内容; 仅在系统复位 (**system reset**) 时才可/应拔出全部块 (`virtio-v1.4-cs01.txt:16288,16295-16296,16317-16319,16414-16415`). 启动时若发现 `plugged_size > 0`, Linux 驱动先发 `UNPLUG_ALL` (`virtio_mem.c:2633-2635,2437-2438`); kdump 内核则只发 `STATE` 查询不插拔 (`virtio_mem.c:2421-2425,2667-2818`).
    - Linux guest 行为与失败/停滞: 驱动自动选择 **SBM** (子块模式, 一个 Linux 内存块含多个 subblock, 可部分插拔) 或 **BBM** (大块模式, `>= 1` 个 Linux 内存块) (`virtio_mem.c:46-57,2561-2602`). 插内存受 `offline_threshold` (默认 1 GiB 或 2 块) 限制, 若 guest 用户态不 online 则以 `-ENOSPC` 停滞 (`virtio_mem.c:154-156,625,1794-1806,2470-2475`). 拔在线内存依赖 `virtio_mem_fake_offline()` -> `alloc_contig_range()` (`virtio_mem.c:1224-1261`), 若页被固定/不可迁移则返 `-EBUSY`; 若设置了模块参数 `unplug_online=0` 则直接跳过在线块并返回 0 永不重试 (`virtio_mem.c:29-31,2138-2141,2296-2298`). 遇到 `-EBUSY`, 宿主 `VIRTIO_MEM_RESP_BUSY` (`-ETXTBSY`, 如迁移冻结期, `1443-1444,1478-1479`) 或 `-ENOMEM` 时, 驱动以 50s -> 300s 指数退避定时器**无限期重试** (`virtio_mem.c:253-254,2476-2512`); 遇到 `VIRTIO_MEM_RESP_ERROR` 则设 `vm->broken = true` 永久停机 (`virtio_mem.c:2429-2430,2494-2499`). 驱动卸载 (`virtio_mem_remove`) 也无法可靠移除已加内存, 只能留着已插块并打印警告 (`virtio_mem.c:3029-3036`). 规范明确允许驱动永远达不到 `requested_size` (`virtio-v1.4-cs01.txt:16397-16399`).
  - **3) virtio-balloon 充放, free page hinting 与 free page reporting (Virtio 1.4 5.5 + Linux `virtio_balloon.c`)**:
    - 充放 (inflate/deflate): 宿主改 `num_pages` (4 KiB 单位, 与 guest 页大小无关), guest 异步分配页提交 `inflateq` 或归还 `deflateq` 并更新 `actual` (`virtio-v1.4-cs01.txt:10178-10193`, footnote 7). guest 内存不足时 `balloon_page_alloc()` 失败仅休眠 200 ms 重试 (`linux/drivers/virtio/virtio_balloon.c:257-266,580-590`), 可能永不收敛; 若协商 `VIRTIO_BALLOON_F_DEFLATE_ON_OOM`, guest 可在 `num_pages >= actual` 时主动放气 (`virtio-v1.4-cs01.txt:10203-10205`, `virtio_balloon.c:912`).
    - 顺序与回收窗口 (`VIRTIO_BALLOON_F_MUST_TELL_HOST`): 未协商该特性时, guest 可在宿主确认 deflate 前就重用气球页, 故设备**只能在收到 inflate 到返回 inflate ack 之间**修改/丢弃页内容 (`virtio-v1.4-cs01.txt:10188-10189,10209-10210,10228-10229`); 协商该特性后, 设备可在 inflate 到 deflate ack 之间修改页, 且设备可在驱动拒绝该特性时令 `FEATURES_OK` 失败 (`10123-10125,10230-10232`).
    - Free Page Hinting (`VIRTIO_BALLOON_F_FREE_PAGE_HINT`): 宿主下发非保留 `free_page_hint_cmd_id` (>=2) 启动, 用于迁移跳过空闲页; 驱动**可在设备消费描述符前就重新释放被 hint 的页**, 设备仅在 guest 自下发 `cmd_id` 后未写该页时才可跳过/丢弃, 下发 `CMD_ID_DONE` 后严禁再修改 (`virtio-v1.4-cs01.txt:10340-10416`).
    - Free Page Reporting (`VIRTIO_BALLOON_F_PAGE_REPORTING`): **完全由 guest 异步发起**, 无 deflateq (`10451-10463,10474`). 驱动在收到 ack 前不得使用已上报页 (`10473`), 收到 ack 后可不通知宿主直接重用 (`10453-10454`); 设备只能在返回 ack 前丢弃/修改页内容 (`10482-10484`), 且若同时协商了 `VIRTIO_BALLOON_F_PAGE_POISON`, 设备绝不可将页改成 `poison_val` 以外的值 (若 `poison_val != 0`, 不可简单 `MADV_DONTNEED` 清零!, `10119-10120,10490-10491`).
  - **4) virtio-pmem (Virtio 1.4 5.19)**:
    - 静态暴露一段持久内存区间: 未协商 `VIRTIO_PMEM_F_SHMEM_REGION` 时由配置字段 `start`/`size` 给出绝对 GPA, 协商后由共享内存区 ID 0 给出 (`virtio-v1.4-cs01.txt:17297-17332`); 规范未定义运行期热缩放. 运行期操作仅由 guest 经 `req_vq` 发异步 `VIRTIO_PMEM_REQ_TYPE_FLUSH`, 设备必须在确保之前所有写入已持久化后才返回 `0` (`17347-17365`).
- 证据: `specs/acpi-6.5/source/05_ACPI_Software_Programming_Model.rst:16769-16779`; `specs/acpi-6.5/source/06_Device_Configuration.rst:3890-3959,4103-4134,4179-4376,4505-4540`; `specs/acpi-6.5/source/09_ACPI_Defined_Devices_and_Device_Specific_Objects.rst:1797-1820,2029-2046`; `linux/drivers/acpi/acpi_memhotplug.c:136-266,341-354`; `linux/drivers/acpi/scan.c:387-557`; `specs-pdf-to-txt/virtio-v1.4-cs01.txt:10098-10233,10340-10492,16194-16566,17275-17366`; `linux/drivers/virtio/virtio_mem.c:29-100,154-156,253-254,625,1224-1261,1436-1517,1794-1806,2138-2141,2296-2298,2415-2513,2561-2636,2985-3133`; `linux/drivers/virtio/virtio_balloon.c:245-338,568-592,912`.
- 对我们的含义:
  - 推断: 所有 guest 配合型缩容/移除操作 (ACPI `_EJ0`, virtio-mem unplug, balloon inflate) 在状态机中都必须是**异步, 可部分完成, 可无限期挂起 (永不收敛)** 的协议状态, 不可当作同步事务阻塞 VMM 控制面.
  - 推断: 迁移期间冻结布局变更 (scope 0.3) 在 virtio-mem 侧有原生协议支撑: 宿主直接返回 `VIRTIO_MEM_RESP_BUSY`, Linux 驱动会自动退避重试而不报 `broken`; 对 virtio-mem 应默认要求 `VIRTIO_MEM_F_UNPLUGGED_INACCESSIBLE` 以允许精准撤除 memslot/DMA 映射, 且设备复位时必须保留已插块位图与内容.
  - 推断: balloon 与 free page reporting 仅修改宿主页驻留 (丢弃页), 不改 KVM memslot; 一旦存在全 RAM 固定的 VFIO 设备, 必须禁止对已固定页执行 balloon/reporting 丢弃 (见 Q8).

## Q8 DMA 映射与固定
- 做法:
  - **VFIO type1 与 IOMMUFD 的映射, 固定与禁止拆分 unmap**:
    - 旧式 `vfio_iommu_type1` (`VFIO_IOMMU_MAP_DMA`) 与新式 `iommufd` (`IOMMU_IOAS_MAP` / `IOMMU_IOAS_MAP_FILE`) 均调用 `pin_user_pages_remote` / `pin_user_pages_fast` 并带 `FOLL_LONGTERM` (`FOLL_PIN | FOLL_LONGTERM`) 长期固定物理页并计入 `RLIMIT_MEMLOCK` (`linux/drivers/vfio/vfio_iommu_type1.c:598,1592-1620`; `linux/drivers/iommu/iommufd/pages.c:797,939,947`; `linux/Documentation/core-api/pin_user_pages.rst:47-53,221-225`). `IOMMU_IOAS_MAP` / `VFIO_IOMMU_MAP_DMA` 均拒绝重叠 IOVA (后者返回 `-EEXIST`, 前者规定 `FIXED_IOVA` 区间必须未用, `vfio_iommu_type1.c:1744-1746`, `linux/include/uapi/linux/iommufd.h:209-210`).
    - **禁止拆分 (bisect) unmap**: VFIO type1 v2 的 `VFIO_IOMMU_UNMAP_DMA` 要求 unmap 范围完整覆盖原有映射边界, 不可切开单个映射 (`vfio_iommu_type1.c:1474-1490`, `linux/include/uapi/linux/vfio.h:1679-1681`); `IOMMU_IOAS_UNMAP` 同样明确 "Splitting or truncating ranges is not allowed" (`linux/include/uapi/linux/iommufd.h:316-319`).
    - `iommufd` 额外支持 `IOMMU_IOAS_COPY` 在多个 IOAS 间共享 `iopt_pages` 以避免重复 pin 和双倍 `RLIMIT_MEMLOCK` 记账 (`iommufd.rst:325-327`, `iommufd.h:289-296`).
  - **对已固定页执行 `madvise` / 丢弃会发生什么 (致命危害)**:
    - 源码搜索证实 `drivers/vfio/` 与 `drivers/iommu/iommufd/` 均**不注册 `mmu_notifier`**.
    - `madvise(MADV_DONTNEED)` 仅检查 `VM_LOCKED` / `VM_PFNMAP` (`linux/mm/madvise.c:896-901`), 不检查 `folio_maybe_dma_pinned()`, 直接调用 `zap_vma_range_batched` -> `zap_present_folio_ptes` (`linux/mm/madvise.c:875-886`, `linux/mm/memory.c:1643-1652,1747-1840`), 清空进程 PTE 并经 KVM `mmu_notifier` 清空 EPT.
    - `madvise(MADV_REMOVE)` / `fallocate(FALLOC_FL_PUNCH_HOLE)` 调用 `vfs_fallocate` -> `shmem_undo_range` -> `truncate_inode_folio` (`linux/mm/madvise.c:1024-1068`, `linux/mm/shmem.c:1359-1402`, `linux/mm/truncate.c:170-178`), 同样无条件 unmap 并移出 pagecache, 不检查 `folio_maybe_dma_pinned()`.
    - 结果: (1) 旧物理页因 VFIO/iommufd 的 `FOLL_PIN` 引用仍未释放给伙伴系统 (宿主内存**未回收**); (2) 下次 CPU/KVM 访问该 GPA 会 fault 出**全新物理页**, 而硬件 IOMMU 页表仍指向**旧物理页** -> 静默 CPU/DMA 视图分裂与数据损坏!
  - **热升级 (live upgrade / fd handover) 下的 vaddr 与进程交接**:
    - **旧式 VFIO (`VFIO_UPDATE_VADDR`)**: 旧进程调用 `VFIO_IOMMU_UNMAP_DMA | VFIO_DMA_UNMAP_FLAG_VADDR` 令 HVA 失效但**保持硬件 IOMMU 映射与 DMA 不断流** (`linux/include/uapi/linux/vfio.h:1696-1700`, `vfio_iommu_type1.c:1503-1522`); 移交 container/device/memfd 给新进程后, 新进程 `mmap` 同一后备并调用 `VFIO_IOMMU_MAP_DMA | VFIO_DMA_MAP_FLAG_VADDR` 更新 `dma->vaddr` 并转移 `locked_vm` 归属 (`vfio.h:1646-1653`, `vfio_iommu_type1.c:1729-1743`). 期间不允许添加 group, 不支持 mdev/`vfio_pin_pages`/`vfio_dma_rw` (`vfio_iommu_type1.c:925-929,1412-1416,2255-2257,3211-3215`), 且内核**不校验新 `vaddr` 是否真指向同一物理后备**, 写错直接损坏内存 (`vfio.h:1648-1650`).
    - **新式 IOMMUFD (直接支持 memfd 移交!)**: `iommufd` 兼容层**刻意拒绝实现 `VFIO_UPDATE_VADDR`** (`linux/drivers/iommu/iommufd/vfio_compat.c:297-306`, 注释称 "It is hard to see how this could be implemented safely"). 取而代之的是原生两件套: 用 **`IOMMU_IOAS_MAP_FILE`** 直接将 memfd (+ offset/length) 映射进 IOAS (不依赖进程虚拟地址, `iommufd.h:251-276`), 热升级移交 `iommufd` 后新进程只需调用 **`IOMMU_IOAS_CHANGE_PROCESS`** 即可原子转移所有 `MAP_FILE` 映射的固定页记账到新进程, 失败时回滚无副作用 (`iommufd.h:1197-1216`)!
  - **virtio-iommu 映射语义 (Virtio 1.4 5.13)**:
    - 由 guest 驱动在 `requestq` 上发送 `ATTACH`/`DETACH`/`MAP`/`UNMAP`/`PROBE` (`specs-pdf-to-txt/virtio-v1.4-cs01.txt:14608-14619,14722-14728`).
    - Domain 随首次 `ATTACH(domain, endpoint)` 创建, 随最后一个 endpoint `DETACH` 销毁; 一个 endpoint 同一时刻最多挂一个 domain, 多 endpoint 可共享 domain (`14826-14837,14892-14893`).
    - `MAP(domain, virt_start, virt_end, phys_start, flags)` 建立闭区间 `[virt_start; virt_end]` 到 `GPA = VA - virt_start + phys_start` 的线性映射; 必须按 `page_size_mask` 最低位对齐, 禁止与现有映射重叠 (返 `VIRTIO_IOMMU_S_INVAL`), 禁止覆盖 `PROBE` 公布的 `RESV_MEM` (`RESERVED`/`MSI`) 区间 (`14759-14760,14915-14990,15161-15188`).
    - `UNMAP(domain, virt_start, virt_end)` **禁止部分拆解单个已有映射** (若边界落在某映射内部则返 `VIRTIO_IOMMU_S_RANGE` 且不删任何项, 见例 (4)), 但可一次删除多个完整映射并跨越未映射空洞 (`14992-15063`).
    - `BYPASS` / `BYPASS_CONFIG`: 未挂载且 `bypass=1` 或挂载到 `VIRTIO_IOMMU_ATTACH_F_BYPASS` domain 的 endpoint 走恒等映射 `IOVA = GPA`; 注意 `bypass` 字段在 device reset 时不应重置, 仅在 system reset 时恢复初值 (`14638-14643,14691-14693,14775-14785`).
- 证据: `linux/Documentation/driver-api/vfio.rst:242-370,546-550`; `linux/Documentation/userspace-api/iommufd.rst:35-65,198-270,303-331`; `linux/include/uapi/linux/vfio.h:1640-1713`; `linux/include/uapi/linux/iommufd.h:180-328,1197-1217`; `linux/drivers/vfio/vfio_iommu_type1.c:598,925-929,1407-1522,1584-1629,1684-1748,2255-2257,3211-3215`; `linux/drivers/iommu/iommufd/pages.c:797,939-947`; `linux/drivers/iommu/iommufd/vfio_compat.c:279-308`; `linux/mm/madvise.c:875-902,1024-1068`; `linux/mm/memory.c:1643-1652,1747-1840`; `linux/mm/shmem.c:1359-1402`; `linux/mm/truncate.c:170-178`; `specs-pdf-to-txt/virtio-v1.4-cs01.txt:14601-15249`.
- 对我们的含义:
  - 推断: 不变量 I7 ("被 DMA 固定的页面不可丢弃") 是内核级硬安全前提, 因为 Linux mm 不会拦截对 pinned 页的 `madvise`, 必须在 VMM 决策层静态/事务级强制: (a) 无 vIOMMU 且有 VFIO 时禁止 balloon/free-page-reporting 丢页; (b) virtio-mem 必须按可插拔块粒度向 VFIO/iommufd 注册独立映射 (因无法拆分 unmap), 且严格执行 "guest 确认 unplug -> 先 DMA unmap -> 后 `madvise` 丢页" 顺序.
  - 推断: 我们的热升级路线 (memfd + fd handover) 与 Linux 新式 **VFIO cdev + IOMMUFD (`IOMMU_IOAS_MAP_FILE` + `IOMMU_IOAS_CHANGE_PROCESS`)** 天生契合, 且避开了旧式 `VFIO_UPDATE_VADDR` 缺乏后备校验且不被 iommufd 兼容层支持的陷阱; 内存后备统一采用 fd-backed (memfd) 有极高长期收益.
  - 推断: virtio-iommu 的 "无拆分 unmap" 语义与 VFIO type1 v2 / IOMMUFD 完全同构, 可直接将 guest 的每个 `[virt_start; virt_end] -> GPA` 映射条目经主内存图解析后投影为 IOAS 映射, 但必须注意: 当主内存图移除某段 GPA 时, 若有 virtio-iommu 条目指向它, 需按引用/映射关系先解除对应 IOAS 映射 (或禁止移除).

## Q9 脏页跟踪
- 做法:
  - **1) KVM 按 slot 脏页位图 (`KVM_GET_DIRTY_LOG` / `KVM_CLEAR_DIRTY_LOG` / `MANUAL_DIRTY_LOG_PROTECT2`)**:
    - 开启: `KVM_SET_USER_MEMORY_REGION(2)` 的 `FLAGS_ONLY` 置位 `KVM_MEM_LOG_DIRTY_PAGES`. 未启用 `KVM_DIRTY_LOG_INITIALLY_SET` 时, x86 在 ioctl 返回前同步完成: (若开启 `eager_page_split`) 拆分大页 -> 写保护 4K 页 (若有 Intel PML 即 `cpu_dirty_log_size`, 则清 4K leaf dirty bit 并写保护 2M/1G 大页) -> **`kvm_flush_remote_tlbs_memslot()`** (`linux/arch/x86/kvm/x86.c:10378-10438`). 因此 ioctl 返回即开启边界成立: 之后全部 vCPU 写入都会被记录.
    - 若启用 `KVM_CAP_MANUAL_DIRTY_LOG_PROTECT2` 的 `KVM_DIRTY_LOG_INITIALLY_SET` (`linux/Documentation/virt/kvm/api.rst:8402-8443`): 创建位图时全置 1 (`kvm_main.c:1708-1709`), 跳过初始写保护和 TLB 刷屏 (`x86.c:10382-10383`), 由用户态后续按 64 页对齐分批调 `KVM_CLEAR_DIRTY_LOG` 渐进开启写保护 (`api.rst:5087-5096`, `kvm_main.c:2397-2447`).
    - 采集与清除顺序 (完整性保证):
      - 非手动模式 (`KVM_GET_DIRTY_LOG`): `kvm_arch_sync_dirty_log()` 先 kick 全部 vCPU 迫使 VM-exit 以刷出硬件 PML 缓冲区 (`x86.c:3936-3953`), 再在 `KVM_MMU_LOCK` 下原子 `xchg(&dirty_bitmap[i], 0)` -> 写保护对应页 -> 锁外 `kvm_flush_remote_tlbs_memslot()` -> `copy_to_user` (`kvm_main.c:2251-2265,2292-2334`). 步骤 2-4 间允许 guest 通过残留 TLB 写, 因为该页已在本次快照标脏且步骤 4 保证返回后新写必入下轮.
      - 手动模式 (`KVM_DIRTY_LOG_MANUAL_PROTECT_ENABLE`): `KVM_GET_DIRTY_LOG` 仅同步 PML 并拷贝位图, 不清位不刷 TLB (`kvm_main.c:2296-2306`); 用户态必须在**读取/发送页内容之前**调用 `KVM_CLEAR_DIRTY_LOG`, 后者以 `atomic_long_fetch_andnot` 清位 -> 写保护 -> 刷远程 TLB (`kvm_main.c:2414-2448`).
    - 关闭/删 slot 边界: 清除 `KVM_MEM_LOG_DIRTY_PAGES` 或 `DELETE` slot 会在 `commit` 阶段释放 `dirty_bitmap` 并恢复大页 (`kvm_main.c:1699-1700,1766-1767`, `x86.c:10366-10376`), **任何未采集的脏位均丢失**.
  - **2) KVM Dirty Ring (`KVM_CAP_DIRTY_LOG_RING` / `_ACQ_REL` / `KVM_RESET_DIRTY_RINGS`)**:
    - 必须在创建任何 vCPU 前通过 `KVM_ENABLE_CAP` 启用且仅可设置一次, ring 大小为 2 的幂 (推荐 >= 64 KiB) (`api.rst:8910-8916`, `kvm_main.c:5055-5091`).
    - x86 同时暴露 `DIRTY_LOG_RING` 和 `DIRTY_LOG_RING_ACQ_REL`, 但**不启用 `NEED_KVM_DIRTY_RING_WITH_BITMAP`** (`linux/arch/x86/kvm/Kconfig:27-28`, `kvm_main.c:5182`), 故 x86 上 dirty ring 与 dirty bitmap **互斥** (`kvm_get_dirty_log` 返回 `-ENXIO`, `kvm_main.c:2277`, `linux/virt/kvm/dirty_ring.c:24-29`).
    - 状态机: 每 vCPU 一条 `struct kvm_dirty_gfn { flags, slot, offset }` 环形数组 (`00` unused -> `01` dirty -> `1X` harvested -> `00` reset, `api.rst:8897-8958`). 用户态必须顺序采集 (不可跳过), 置 `RESET` 位后调用 `KVM_RESET_DIRTY_RINGS` (内核串行重保护并调用 `kvm_flush_remote_tlbs(kvm)`, `kvm_main.c:5093-5116`, `dirty_ring.c:106-217`), 且**必须在读页内容前调用 reset** (`api.rst:8953-8957`). ring 满触发 `KVM_EXIT_DIRTY_RING_FULL` (`api.rst:8959-8960`, `dirty_ring.c:240-250`).
    - **关键差异 (PML 刷出)**: 读用户态 mmap 的 dirty ring **不会**自动触发 PML 刷出, 用户态必须显式向 vCPU 发信号将其踢出 `KVM_RUN` 才能保证硬件脏页缓冲落入 ring (`api.rst:8962-8968`).
    - `mark_page_dirty_in_slot()` 要求在运行 vCPU 上下文推送 ring (`kvm_main.c:3613-3636`), `kvm_reset_dirty_gfn()` 若发现 memslot 已删或越界则静默跳过 (`dirty_ring.c:64-68`).
  - **3) 硬件 DMA 侧脏页 (VFIO / IOMMUFD)**:
    - 旧式 VFIO `VFIO_IOMMU_DIRTY_PAGES` (`START`/`STOP`/`GET_BITMAP`) 及 `VFIO_DMA_UNMAP_FLAG_GET_DIRTY_BITMAP`: 在无设备/IOMMU 脏页上报支持时, 对所有已固定且映射的页**保守全标脏** (`vfio_iommu_type1.c:1285-1290`, `vfio.h:1683-1691,1722-1770`).
    - 新式 IOMMUFD `IOMMU_HWPT_SET_DIRTY_TRACKING` + `IOMMU_HWPT_GET_DIRTY_BITMAP`: 走硬件 IOMMU 页表脏位, 默认读并清位 (可用 `NO_CLEAR` 配合紧随 unmap); 要求查询区间完整包裹 IOPTE (不可切开脏大页 IOPTE, 否则失败且脏状态变为未知需重启跟踪, `iommufd.h:825-892`).
- 证据: `linux/Documentation/virt/kvm/api.rst:354-390,5065-5105,8402-8443,8884-9007`; `linux/virt/kvm/kvm_main.c:1698-1711,1766-1767,2245-2450,3613-3636,5015-5030,5055-5201`; `linux/virt/kvm/dirty_ring.c:24-250`; `linux/arch/x86/kvm/x86.c:3936-3953,10312-10439`; `linux/arch/x86/kvm/Kconfig:27-28`; `linux/include/uapi/linux/vfio.h:1683-1691,1722-1770`; `linux/drivers/vfio/vfio_iommu_type1.c:1285-1290,2971-3060`; `linux/include/uapi/linux/iommufd.h:820-892`.
- 对我们的含义:
  - 推断: 开启边界上, KVM 位图模式在 `KVM_SET_USER_MEMORY_REGION` 返回后 (或 `INITIALLY_SET` 首轮全脏) 已对 vCPU 完备, 但 VMM 自身设备 Worker 和 vhost-user 写入不在 KVM 视野内, 必须在开启 KVM 脏页前/同时切换用户态脏页记录并处理在途写 (先启记录或首轮全标脏, 并在写后/采集前做内存序同步).
  - 推断: 采集协议必须遵守 **"先清位+重保护+刷 TLB (KVM) / 先快照清零 (用户态位图), 再读页内容"** 的顺序 (对应 `KVM_CLEAR_DIRTY_LOG` / `KVM_RESET_DIRTY_RINGS` 顺序要求), 才能保证并发写不丢脏 (I5).
  - 推断: 迁移期间冻结布局变更 (scope 0.3) 必须在纯决策层状态机强制拒绝 memslot 增删移 (并使 virtio-mem 返回 `VIRTIO_MEM_RESP_BUSY`), 因为删除 memslot 会丢失 KVM 位图脏位并让 dirty ring 里对应 `slot` 失效/发生 slot ID 复用歧义; x86 基线建议优先采用 `KVM_CAP_MANUAL_DIRTY_LOG_PROTECT2` (`MANUAL_PROTECT_ENABLE | INITIALLY_SET`), dirty ring 因需创建 vCPU 前静态决定且需发信号踢 vCPU 刷 PML, 可作为后续可选优化.

## 已知缺陷与痛点
- **`KVM_X86_QUIRK_SLOT_ZAP_ALL` 默认全量清 EPT**: 默认情况下普通 x86 VM 只要删除或移动任意一个 memslot, KVM 会**清空全部 memslot 与全部地址空间的所有 SPTE** (`linux/Documentation/virt/kvm/api.rst:8740-8748`, `linux/arch/x86/kvm/mmu/mmu.c:7720-7741`, `linux/arch/x86/kvm/x86.c:145`). 若做高频按块拆装 memslot (如 virtio-mem 或 BAR 重映射) 而不关闭该 quirk, 会造成全局 EPT 抖动!
- **指令模拟器遇到 `KVM_MEMSLOT_INVALID` 误退化为 MMIO**: `arch/x86/kvm/x86.c:5146-5155` 注释直言这是数十年历史 ABI ("technically wrong if there is a memslot... historical ABI for decades"), 在 slot 删除/移动中段若恰好走到模拟访存, 会产生虚假 `KVM_EXIT_MMIO`.
- **旧版 `KVM_CAP_MANUAL_DIRTY_LOG_PROTECT` (v1) 有严重 bug**: `api.rst:8438-8442` 明确告诫绝不可使用 v1, 必须检测并使用 `KVM_CAP_MANUAL_DIRTY_LOG_PROTECT2`.
- **`KVM_GET_DIRTY_LOG` 非手动模式下 `copy_to_user` 失败会破坏位图一致性**: `kvm_main.c:2346-2350` 注释说明先清位后拷贝, 失败时脏位图可能已损坏 (仅靠 TLB flush 保证后续写可重新记录).
- **KVM `gfn_to_page` 存在 `FOLL_PIN` 历史 FIXME**: `kvm_main.c:3189` 标注 `FIXME: Users of this API likely need to FOLL_PIN the page, not just elevate` (说明内核内部也长期受 GUP vs pin 问题困扰).
- **`VFIO_UPDATE_VADDR` 安全缺陷与 IOMMUFD 兼容层拒不支持**: `vfio.h:1648-1650` 依赖用户态自觉保证新旧 `vaddr` 指向同一物理对象否则损坏内存; `iommufd/vfio_compat.c:297-306` 明确拒绝支持 `VFIO_UPDATE_VADDR` ("It is hard to see how this could be implemented safely"); 且 `vfio.rst:258-263` 与 `iommufd.rst:369-370` 承认 IOMMUFD VFIO 兼容层仍存在功能缺口 (如 DMA mapping MMIO).
- **Linux mm 缺少对 DMA-pinned 页 `madvise` 的防护**: `Documentation/core-api/pin_user_pages.rst:207-209` 直接写明 "It's a TODO item here: fill in the details once that's worked out"; `madvise(MADV_DONTNEED/MADV_REMOVE)` 会静默分裂 CPU 与 IOMMU 视图.
- **Linux guest `virtio_mem` 已知短板**: `virtio_mem.c:662-664` (`TODO: Linux MM does not properly clean up yet in all cases where adding of memory failed - especially on -ENOMEM`); `virtio_mem.c:1231-1236` (`TODO` 称 `alloc_contig_range()` 对临时 pin/PCP 页处理不够强, 只能硬编码重试 5 次); `virtio_mem.c:3029-3036` 卸载驱动无法回收已添加内存.
- **Linux guest `acpi_memhotplug` 无热插回滚**: `acpi_memhotplug.c:200-202` 明确注释 "We don't have memory-hot-add rollback function, now"; 多段 `_CRS` 只要有一段成功即算整体成功 (`242-250`).
- **IOMMUFD `IOMMU_HWPT_GET_DIRTY_BITMAP` 失败不可恢复**: `iommufd.h:875-879` 指出若范围切开脏大页 IOPTE 会失败, 且 "On failure the dirty state becomes unknown and the userspace must restart".

## 对假设 H1-H5 的证据
- **H1** (预留 HVA 区间与 VM 同寿, 回收只靠丢页与 memslot 变更): **支持** (但受 VFIO/I7 强约束).
  - 支持证据: KVM `api.rst:1414-1417` 与 `kvm_main.c:729-777` 证实 HVA 区间保持映射时 `madvise` 丢页会经 `mmu_notifier` 自动反映到 EPT; Virtio 1.4 `16411-16413` 允许单 slot + 丢页语义; 保持 VMA 存活从根上消除用户态 `munmap` 悬挂访问 (I3).
  - 边界约束: 一旦引入 VFIO/IOMMUFD, 因无 `mmu_notifier` 且 `madvise` 不检查 `FOLL_PIN` (`mm/madvise.c:896-901`, `mm/truncate.c:175-177`), 必须先 DMA unmap 再丢页, 且因禁止拆分 unmap (`vfio_iommu_type1.c:1482-1490`, `iommufd.h:316-319`), 需按回收块粒度注册 DMA 映射.
- **H2** (不引入优先级叠加, 宿主区域构造不重叠 + BAR 窗口约束与对称冲突排除): **支持**.
  - 证据: PCIe Base 7.1 未规定冲突 BAR 优先级并将 BAR 重叠视为配置错误/安全风险 (`7.5.1.2.1` `66404-66406`, `11.3.8` `107032-107037`, `11.6.3` `109215-109216`), 桥窗口外访问终结为 UR (`6.2.8.1` `48702-48703`, `7.5.1.3.8-9` `67149-67197`), MSI-X 4 KiB 页隔离允许拆段 mmap 无需叠加 (`7.7.2` `71995-72001`); KVM 严格要求同地址空间 memslot 不重叠 (`api.rst:1398`, `kvm_main.c:2128-2130`).
- **H3** (采用 vm-memory 0.18 作为访问层): **无关** (本调研范围限于 Linux 内核与 PCIe/Virtio/ACPI 规范, 未覆盖 Rust crate `vm-memory`).
- **H4** (slot ID 与 GPA 分配作为记录重放而非恢复重算): **支持**.
  - 证据: KVM 将 `slot` ID 直接暴露在 `KVM_GET_DIRTY_LOG` / `KVM_CLEAR_DIRTY_LOG` / dirty ring `kvm_dirty_gfn.slot` 的 UAPI 契约中 (`api.rst:367,5078,8899`), 且不可原地改变 slot 大小或后备 (`kvm_main.c:2115-2118`); Virtio-mem 禁止除系统复位外改变 `addr`/`region_size`/`block_size` (`virtio-v1.4-cs01.txt:16288`); ACPI `PNP0C80` 的 `_CRS` 将固定 GPA 暴露给 guest (`09_ACPI_Defined_Devices_and_Device_Specific_Objects.rst:1816-1817`). 记录重放可保证跨快照/热升级的标识与地址严格等价 (I6).
- **H5** (vIOMMU 映射表是 guest 驱动的独立状态, 不并入主内存图): **支持**.
  - 证据: Virtio 1.4 `5.13` 定义的 virtio-iommu 是独立的 `domain -> { [virt_start; virt_end] -> GPA, flags }` 与 `endpoint -> domain` + `bypass` 状态机 (`virtio-v1.4-cs01.txt:14608-14619,14692-14693,14915-15063`), 独立于物理内存槽位与宿主后备; Linux IOMMUFD 也将 `IOAS`/`HWPT_NESTED` 与 KVM memslot 彻底解耦 (`iommufd.rst:35-65`).

## 问题清单之外的新发现
- **IOMMUFD 原生热升级原语 (`IOMMU_IOAS_MAP_FILE` + `IOMMU_IOAS_CHANGE_PROCESS`)**: Linux 7.4 的 iommufd 已原生支持直接以 memfd 建 DMA 映射并在进程间原子移交 pin 记账 (`linux/include/uapi/linux/iommufd.h:251-276,1197-1216`), 同时明确放弃兼容旧式 `VFIO_UPDATE_VADDR` (`vfio_compat.c:297-306`). 推断: 在设计 Q3 (后备与所有权) 与 Q10 (热升级) 时, 将 guest RAM 统一落到 memfd 不仅服务 KVM/vhost-user, 还能直接对接下一代 VFIO cdev + IOMMUFD 热升级, 无需维护脆弱的 vaddr 重绑协议.
- **关闭 `KVM_X86_QUIRK_SLOT_ZAP_ALL` 的性能与正确性权衡**: KVM x86 默认开启 `KVM_X86_QUIRK_SLOT_ZAP_ALL`, 任何单 slot 的 `DELETE`/`MOVE` 都会全量清空所有 memslot 的 EPT (`api.rst:8740-8748`, `mmu.c:7720-7741`). 推断: 后续采用动态 memslot (virtio-mem / BAR mmap) 时应主动通过 `KVM_CAP_DISABLE_QUIRKS2` 禁用此 quirk, 避免局部热插拔拖垮全 VM 访存性能.
- **KVM `KVM_PRE_FAULT_MEMORY` 与 `KVM_MEMSLOT_INVALID` 交互**: `KVM_PRE_FAULT_MEMORY` (`api.rst:6528-6550`) 在遇到 `KVM_MEMSLOT_INVALID` 时不会静默重试而是返回 `-EAGAIN` (`mmu.c:4794-4797`), 未来若用于热升级/迁移后预建 EPT, 调用外壳需处理 `-EAGAIN` 重试.
- **Virtio-mem 的 `VIRTIO_MEM_F_PERSISTENT_SUSPEND` 与 `balloon` 的 `PAGE_POISON` 陷阱**: Linux 7.4 `virtio_mem.c:3097-3103` 在未协商 `VIRTIO_MEM_F_PERSISTENT_SUSPEND` 且有已插内存时直接拒绝 guest 挂起 (S3); 而 `virtio-balloon` 若协商了 `VIRTIO_BALLOON_F_PAGE_POISON` 且 `poison_val != 0`, free page reporting 严禁把上报页清零 (`virtio-v1.4-cs01.txt:10490-10491`), 实现丢页优化时必须检查该特性.
- **x86 `KVM_SET_TSS_ADDR` 保留区约束**: Intel 宿主上 x86 KVM 要求在 4 GiB 以下设置 3 页 TSS 地址且不得与任何 memslot 或 MMIO 冲突 (`api.rst:1451-1468`), 属于 Q11 架构固定布局账本必须记录的硬保留区间.

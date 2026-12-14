# 内存子系统研究计划

> 状态: 研究计划. M0 (对照调研) 已完成并通过评审, 见 `docs/drafts/memory-survey.md`. M1 与 M2 交替推进: 先以试验台探针获取内核事实, 观测记入 `docs/drafts/memory-findings.md`, 模型草案随之演进; `crates/memory` 在探针之后再建. 产出依次为: 对照调研, 试验台观测与模型草案, `memory` crate 纯层与试验台场景, 协议规约. 原 `docs/drafts/memory.md` (Gemini 辅助) 作为输入之一, 待本研究结论回写或替换. Q5 已定 (见 `docs/drafts/memory-q5.md`). M1 模型草案见 `docs/drafts/memory.md`. 2026-12-08 起, 用户授权内存领域设计由调研方依据研究结论直接定案.

## 0. M0 评审决定

| 问题 | 决定 | 理由与备注 |
| :--- | :--- | :--- |
| Q1 | virtio-pmem 纳入主内存图统一管理 (与 RAM 共用放置记录, memslot 投影与不重叠检查) | 在试验台 (S9) 观察其对 DMA 视图, vhost-user 与回收协议的影响; 影响不可接受时再拆出 |
| Q2 | sub-page VFIO BAR, BAR 内 MSI-X 陷入等 VFIO 细节暂取最简处理 | 不影响当前主要目标; 在代码与文档中留注释, 随后续 VFIO, IOMMU 与 MSI-X 研究再回看 |
| Q3 | guest RAM 默认使用 sealed memfd (`F_SEAL_SHRINK`, `F_SEAL_GROW`, `F_SEAL_SEAL`) 并以 `MAP_SHARED` 映射 | 同时服务热升级 fd 移交, vhost-user, IOMMUFD `IOMMU_IOAS_MAP_FILE` 与快照布局 |
| Q4 | `vm-memory 0.18` 仅作薄适配; 阻塞/异步 I/O 用读写分型租约 (`GuestReadLease` / `GuestWriteLease`), 不可撤销启动 RAM 用零计数 `Static`, 可撤销单元计数; 写租约遵循 "写完 -> 实时读动态开关标脏 -> 释租约" | 详见 `docs/drafts/memory.md` §7 (2026-12-08 定案) |
| Q5 | RAM 预留 VA 与 VM 同寿, 回收只打洞; 视图以不可变快照原子发布; 短临界区用 QSBR 宽限期, 长寿命读者持细粒度租约; 统一 retire 协议 (投影撤销 + 宽限期 + 租约归零 -> 提交点), 违约语义由各设备声明 (基线只需 `Trap`) | TLA+ 8 个配置 (docs/specs/q5) 与 S3 实测 (F9-F12) 支持; 详见 docs/drafts/memory-q5.md |
| Q6 | virtio-mem 采用粗粒度动态 slot 折衷 (块 < slot < 区域), slot 默认 1 GiB (高级配置可改), 末 slot 可较小; slot ID 按激活分配并作为记录重放 (H4 采纳) | 恢复时以纯函数校验记录一致性; 接受老内核 slot 上限 (509) 带来的限制; 详见 `docs/drafts/memory.md` §3.1 (2026-12-08 定案) |
| Q9 | 默认使用 KVM dirty log (`KVM_CAP_MANUAL_DIRTY_LOG_PROTECT2`); dirty ring 作为配置开关 | dirty ring 只在少数场景带来性能收益, 且须在创建 vCPU 前静态决定 |
| Q10 | 延后 | 稀疏导出作为实用能力保留; 不排斥按后备分多个内存文件; 增量快照与快照树需要更多内核侧配合 (例如新的文件系统能力), 延后 |
| Q11 | 混合策略: `MemoryMap` 内部零冗余 (`backings` / `gpa_ledger` / `slot_ledger`), 设备位图与 BAR/vIOMMU 各归唯一所有者, 派生值不持久化; 恢复前经纯函数 `validate_restore` 交叉验证并签发 `ValidatedRestore` 证明 | 详见 `docs/drafts/memory.md` §9 (2026-12-08 定案) |
| 主线 | `KvmVm` 改为两阶段: 先注册初始 memslot, 再创建 irqchip 与 PIT2, 最后创建 vCPU | Linux 6.18+ io_bus 设备注册 (irqchip, PIT2, ioeventfd) 之后的首次 memslot 更新即使零读者也阻塞 2~3 个 jiffies (取决于 CONFIG_HZ); Intel VMX 与开启 AVIC 的 AMD 在首个 vCPU 创建时仍付一次, 可在其前穿插内核加载等非 KVM 初始化来消化 (见 docs/drafts/memory-survey.md 附 2) |

## 1. 目标与非目标

**目标**: 确定 guest 内存子系统的模型, 使其:

- 满足 `docs/scope.md` 0.1 / 0.2 / 0.3 的约束: 布局运行时可增可减; 资源分配作为记录重放; 状态可序列化且与进程解耦; 可能被 DMA 映射并固定; 需要脏页跟踪; VFIO 与 balloon / virtio-mem / precopy 的组合语义.
- 为形式化验证给出清晰的状态, 操作与不变量, 并明确哪些部分是纯决策, 哪些是并发协议, 哪些是外壳副作用.
- 给出可供主线采用的 crate 边界与接口, 必要时修订 `docs/crates.md`.

**非目标** (模型不得排斥, 但本轮不实现): 机密计算 (`guest_memfd`), NUMA 策略, postcopy (`userfaultfd`), 性能调优.

## 2. 研究问题

每个问题都要落到一个可检验的结论 (决定加理由), 并注明影响哪些其他组件.

### Q1 事实来源与派生视图
- guest 物理内存图的唯一事实来源是什么, 包含哪些信息?
- 派生视图有哪些: KVM memslot, VMM/设备 Worker 的访问视图, VFIO/iommufd DMA 映射, vhost-user 共享区域, 快照/导出视图.
- 哪些视图是事实来源的纯投影, 哪些自带独立状态? 例如 virtio-iommu 的映射由 guest 驱动, 不是主图的投影.
- 已定 (M0): virtio-pmem 纳入主内存图统一管理, 在试验台 S9 观察影响.

### Q2 地址空间组合
- RAM, 固件/ROM, MMIO 空洞, 以宿主内存为后备的设备内存 (virtio-pmem, virtiofs DAX 窗口, VFIO BAR mmap) 如何共存?
- 已定方向: 作为现代 VMM, 不承担旧芯片组包袱 (VGA 窗口, PAM 影子区, SMRAM/TSEG, isa-bios 别名, pflash romd 模式), 不引入 QEMU 式的优先级叠加与展平 (FlatView). 区域分为两层:
  - **宿主放置**: RAM, DIMM, virtio-mem 区域, 固件, 固定 MMIO (LAPIC, IOAPIC, ECAM) 由 VMM 分配, 经 `RangeLedger` 在构造时保证不重叠.
  - **guest 放置**: BAR 地址由 guest 编程, 无法在构造时保证. 由一个纯函数根据当前配置空间状态决定解码集合:
    - BAR 必须完全落在 ACPI `_CRS` 公布的 host bridge 窗口内才解码; 窗口与 RAM 不相交, 因此 "BAR 压在 RAM 上" 从构造上不会发生.
    - 互相冲突的 BAR 一律不解码 (对称排除), 不采用先到先得或后写覆盖.
  - 该纯函数位于 `pci` 与 `vmm::decision` 的交界, 本研究只确定它对内存图与 memslot 视图的影响.
- 已核实 (M0, 见 `docs/drafts/memory-survey.md` Q2):
  - PCIe 7.1 未规定冲突 BAR 的解码优先级, 并将 BAR 重叠视为配置错误; 窗口外与 Memory Space Enable 为 0 时的访问终止为 Unsupported Request; 上述选择合规;
  - 未解码访问: 读返回全 1 (Root Complex 惯例), 写静默丢弃;
  - PCIe 7.1 §7.7.2 保证 MSI-X 结构不与其他寄存器共享 4 KiB 页, 允许按页拆分 mmap 段;
  - KVM 拒绝重叠 memslot (`-EEXIST`), 上述策略在构造上满足该要求.
- 暂缓 (M0 决定): sub-page VFIO BAR 与 BAR 内 MSI-X 陷入等 VFIO 细节先取最简处理 (相关区域不进入 memslot, 访问全部陷入), 在代码中留注释, 随后续 VFIO, IOMMU 与 MSI-X 研究再回看.
- QEMU 中重叠的来源: `qemu/hw/i386/pc.c` (PCI 地址空间以优先级 -1 叠在 RAM 之下), `qemu/hw/pci/pci.c` (BAR 以优先级 1 叠加), `qemu/hw/pci-host/q35.c` (SMRAM/TSEG), `qemu/hw/i386/x86-bios.c` (isa-bios 别名), `qemu/hw/i386/pc_sysfw.c` (pflash), `qemu/hw/vfio/pci-quirks.c` (VFIO quirk 覆盖).

### Q3 后备与所有权
- 后备种类: anon, memfd, hugetlbfs, file, shared/private, 以及未来的 `guest_memfd`.
- 后备 (宿主对象) 与放置 (GPA 区域) 的关系: 一对一, 一个后备对应多个放置 (别名), 一个大后备按块部分暴露 (virtio-mem).
- 谁拥有映射; 热升级与 vhost-user 是否要求后备始终由 fd 提供.
- 已定 (M0): guest RAM 默认使用 sealed memfd 并以 `MAP_SHARED` 映射; 匿名 `MAP_PRIVATE` 不作为默认路径, 是否保留由 M1 决定. 模型不依赖别名, 以兼容未来的 `guest_memfd`.
- 实现约束: 正式代码不得硬编码页大小. 宿主页大小在运行时获取 (如 `sysconf(_SC_PAGESIZE)`); 后备页大小 (例如 hugetlbfs 的 2 MiB / 1 GiB) 作为后备属性记录; guest 架构页粒度作为 `arch` 下的具名常量. 试验台代码不受此限.

### Q4 访问模型
- guest 是不可信的并发写者. VMM 与设备如何在 Rust 语义下安全读写 guest 内存 (volatile 访问, ring 索引的原子访问, 越界与权限失败的表达)?
- 用户态写入如何保证进入脏页记录?
- 访问层是直接采用 vm-memory 0.18 (`GuestMemoryBackend`, 带 `Permissions` 与 IOMMU 的 `GuestMemory`, `Bitmap`, `VolatileSlice`) 作为核心, 还是只作为兼容层 (`linux-loader`, `virtio-queue` 依赖它)?
- Firecracker 的 `GuestMemorySlice` (预解析指针, 本身不保活映射) 说明了什么取舍?

### Q5 视图发布与回收 (并发协议)
- 布局变化后, 正在运行的访问者如何看到新布局? 旧后备何时可以解除映射?
- 候选方案:
  - (a) 停住全部访问者 (quiesce) 后变更.
  - (b) `Arc` 加原子替换, 引用计数保活 (Cloud Hypervisor `GuestMemoryAtomic`).
  - (c) epoch / RCU (QEMU).
  - (d) 虚拟地址区间与 VM 同寿, 不 `munmap`, 回收只做页面丢弃与 memslot 变更 (Firecracker 的注释表明 balloon 与 virtio-mem 保留虚拟地址区间).
- 与 KVM 侧的配合: memslot 删除与在途 vCPU 访问 (KVM 内部用 SRCU); guest 可见的顺序 (先就绪再告知 guest, 先得到 guest 确认再移除).
- 本研究重点 (M0): 调研表明 QEMU, Cloud Hypervisor 与 Firecracker 在 RAM 收缩上都避免运行期 `munmap`; 仍需深入研究的是新增区域的发布, 热拔设备内存的回收, 以及重叠 memslot 替换时的 vCPU 抑制 (KVM 指令模拟路径会把 `KVM_MEMSLOT_INVALID` 退化为 MMIO exit).
- 已定, 见 `docs/drafts/memory-q5.md`.

### Q6 KVM memslot 策略
- 内存图到 memslot 的映射: 每区域一个 slot, 还是按块拆分 (QEMU virtio-mem 的 dynamic-memslots, Firecracker `GuestMemorySlot`)?
- 需要核实的约束:
  - slot 数量上限 (`KVM_CAP_NR_MEMSLOTS`);
  - KVM 是否提供带不同后备的原子替换, 还是只有 create/delete/move/flags-only, 从而要求变更期间抑制 vCPU;
  - 按 slot 的脏页日志;
  - 大页对齐.
- 已定 (M0): virtio-mem 采用粗粒度动态 slot (块 < slot < 区域, 参考 Firecracker 的 128 MiB slot 与 QEMU 的 dynamic-memslots), 具体粒度由 S8 实测确定; slot ID 作为记录重放 (见 H4), 接受老内核 (509 个 slot) 的限制.
- 补充约束 (M0): 动态 slot 场景考虑通过 `KVM_CAP_DISABLE_QUIRKS2` 关闭 `KVM_X86_QUIRK_SLOT_ZAP_ALL`; 初始 memslot 集中在 io_bus 设备注册 (irqchip, PIT2, ioeventfd) 之前完成, 避免交错 (Linux 6.18+ 每次交错多付 2~3 个 jiffies, 见 docs/drafts/memory-survey.md 附 2); GPA 与 HVA 的低 21 位 (条件允许时 30 位) 保持一致以保留大页映射.

### Q7 动态变化的种类与语义
逐一列出以下操作:
- 启动布局;
- ACPI DIMM 热插;
- virtio-mem 块插拔;
- balloon 充放与 free page reporting;
- virtio-pmem;
- 宿主后备 BAR 的映射与解除.

对每种操作回答:
- 由谁发起;
- guest 是否可能永不响应 (对应 `docs/lifecycle.md` 的 "等待 guest" 类操作);
- 改变哪些视图;
- 有什么顺序约束;
- 失败时在哪里回滚;
- 与固定内存 (VFIO) 如何冲突.

补充约束 (M0): balloon 协商 `VIRTIO_BALLOON_F_PAGE_POISON` 且 `poison_val` 非 0 时不得清零丢页; 宿主页大于 4 KiB 时只丢弃被完整覆盖的宿主页; virtio-mem 默认要求 `VIRTIO_MEM_F_UNPLUGGED_INACCESSIBLE`, 迁移冻结期回复 `VIRTIO_MEM_RESP_BUSY` 而非 `ERROR`; 设备复位不得改变已插块状态与内容.

### Q8 DMA 映射与固定
- 无 vIOMMU: VFIO type1 / iommufd 以 IOVA = GPA 映射全部 RAM 并固定页面. 与 balloon 互斥, virtio-mem 插拔时同步映射 (参照 QEMU 的 RamDiscardManager).
- 有 virtio-iommu: 映射表由 guest 驱动, 是需要快照的独立状态.
- 模型如何统一表达这两种模式?
- 补充 (M0): 有 vIOMMU 时如何阻止或吊销指向待拔 virtio-mem 块的 IOVA 映射 (QEMU 在此存在悬空 pin 漏洞); 后续 VFIO 优先面向 cdev + IOMMUFD (`IOMMU_IOAS_MAP_FILE` 与 `IOMMU_IOAS_CHANGE_PROCESS`), 不使用 `VFIO_UPDATE_VADDR`.

### Q9 脏页跟踪
- 来源: KVM dirty log bitmap / dirty ring, VMM 用户态设备写入, vhost-user log, VFIO 设备侧脏页 (后置).
- 组合方式为并集. 需要回答:
  - 完整性如何保证?
  - 开启与关闭的边界上, 正在进行的写入如何处理?
  - 迁移期间冻结布局调整 (scope 0.3) 应在哪一层强制?
- 已定 (M0): 默认使用 KVM dirty log (`KVM_CAP_MANUAL_DIRTY_LOG_PROTECT2`, 读页前调用 `KVM_CLEAR_DIRTY_LOG`); dirty ring 作为配置开关 (须在创建 vCPU 前决定, 在 x86 上与 dirty log 互斥).

### Q10 快照, 迁移与热升级
- 什么被持久化: 内存图 (数据, 可重放), 内容 (按后备导出, 零页与稀疏处理).
- 热升级时什么被移交: fd 加内存图.
- 恢复顺序: 重放内存图 -> 重新映射后备 -> 注册 memslot -> 恢复 DMA 映射.
- 每类状态各属于 "纯数据" 还是 "所有者"?
- 已定 (M0): 本问题延后. 稀疏导出作为实用能力保留; 不排斥按后备分多个内存文件; 增量快照与快照树延后, 它们需要更多内核侧配合 (例如新的文件系统能力). 恢复入口的跨组件纯函数校验 (参考 Firecracker `validate_layout`) 与 virtio-mem 位图先于内容传输 (参考 QEMU early_migration) 记为备选.

### Q11 资源记录
- GPA 窗口, DIMM 槽, virtio-mem 区域, BAR 的分配, 与 slot ID 一起, 作为 `primitive` 账本 (`RangeLedger` / `IdLedger`) 记录.
- 哪些属于固定的架构布局, 哪些需要分配?
- 重放一致性如何覆盖这些记录?
- 补充 (M0): x86-64 固定布局须计入的硬保留区间: AMD HyperTransport 洞 `1012 GiB..1 TiB`, KVM 的 3 页 TSS 与 1 页 identity map, 物理地址空间顶部 64 KiB.

### Q12 形式化切分
- 把上述内容划分为三类: 纯决策层 (内存图代数, 变更计划, slot 策略, 校验), 并发协议 (Q5, Q7, Q9 中的握手与发布回收), 外壳 (mmap, ioctl, fd).
- 为每层给出候选验证手段. 工具选择推迟, 但代码先保持在可验证的子集内.

## 3. 待检验的不变量 (初稿)

- **I1 不重叠**: 内存图中的区域两两不重叠, 且落在合法窗口内.
- **I2 投影一致**: 每次事务提交后, 每个投影型视图等于内存图的投影.
- **I3 无悬挂访问**: 任何访问者都不会经由视图访问已解除映射的宿主内存.
- **I4 guest 可见顺序**: guest 被告知存在的 RAM 一定已就绪; 在 guest 确认之前, 任何视图都不移除它.
- **I5 脏页完整**: 跟踪期间对 guest 内存的每次写入, 都被至少一个来源记录.
- **I6 重放一致**: 从快照恢复得到的内存图与资源记录, 和快照时等价.
- **I7 固定约束**: 被 DMA 固定的页面不会被丢弃或回收.
- **I8 BAR 解码与顺序无关**: BAR 解码集合只由当前配置空间状态与 host bridge 窗口决定, 与 guest 的写入顺序无关; 解码出的 BAR 互不重叠, 也不与宿主放置的区域重叠.

## 4. 初始假设 (待证实或推翻, 不是结论)

- **H1**: 按最大内存预留虚拟地址区间, 映射与 VM 同寿, 回收只靠页面丢弃与 memslot 变更 (Q5 的方案 d), 可以从构造上消除悬挂访问 (I3), 显著降低协议验证难度.
- **H2**: 不引入优先级叠加. 宿主放置的区域在构造时不重叠; guest 放置的 BAR 采用 "窗口约束 + 对称冲突排除" 决定解码, 从而 KVM memslot 视图天然不重叠.
- **H3**: 采用 vm-memory 0.18 作为访问层, 自有模型负责布局, 事务与记录. (M0: 调研支持, 但限定为薄适配层, 纯决策层不依赖 vm-memory 类型; 不采用其 `ReadVolatile` 自动标脏, `AtomicBitmap` 与 `IommuMemory`.)
- **H4** (M0 已采纳): slot ID 与 GPA 分配作为记录重放, 不在恢复时重算; 恢复时以纯函数校验记录之间的一致性.
- **H5**: vIOMMU 映射表是 guest 驱动的独立状态, 不并入主内存图.

## 5. 对照调研

产出 `docs/drafts/memory-survey.md`: 按问题编号整理对照表, 并记录各实现的已知缺陷与痛点 (附代码位置).

| 对象 | 重点位置 (`.references/` 下) | 主要对应问题 |
| :--- | :--- | :--- |
| QEMU | `qemu/system/memory.c` (MemoryRegion, FlatView, AddressSpace, RCU), `qemu/system/physmem.c` (RAMBlock, 脏页位图), `qemu/include/system/ram-discard-manager.h` 与 `qemu/system/ram-discard-manager.c`, `qemu/hw/virtio/virtio-mem.c`, `qemu/hw/virtio/virtio-balloon.c`, `qemu/accel/kvm/kvm-all.c` (memory listener 与 memslot), `qemu/migration/ram.c` | Q1, Q2, Q5, Q6, Q8, Q9 |
| Cloud Hypervisor | `cloud-hypervisor/vmm/src/memory_manager.rs` (zone, ACPI 热插, virtio-mem, `GuestMemoryAtomic`, 快照), `cloud-hypervisor/virtio-devices/src/mem.rs`, `cloud-hypervisor/virtio-devices/src/balloon.rs`, `cloud-hypervisor/vm-migration/src`, `cloud-hypervisor/vm-allocator/src` | Q3, Q5, Q7, Q10, Q11 |
| Firecracker | `firecracker/src/vmm/src/vstate/memory.rs` (`GuestRegionMmapExt`, `GuestMemorySlot`, `MemfdBacking`), `firecracker/src/vmm/src/vstate/memory_slice.rs` (`DirtyTracking`, 预解析切片), `firecracker/src/vmm/src/devices/virtio/mem`, `firecracker/src/vmm/src/devices/virtio/balloon`, `firecracker/src/vmm/src/persist.rs`, `firecracker/src/vmm/src/mem_backend.rs`, `firecracker/src/vmm/src/vfio.rs`, `firecracker/docs/memory-hotplug.md`, `firecracker/docs/ballooning.md` | Q4, Q5, Q6, Q9, Q10 |
| vm-memory 0.18 | cargo registry 中 `vm-memory-0.18.0/src/`: `guest_memory.rs`, `iommu.rs`, `bitmap/`, `atomic.rs`, `volatile_memory.rs`; 以及 `linux-loader` 与 `virtio-queue` 对它的依赖面 | Q4, Q8 |
| Linux | `linux/Documentation/virt/kvm/api.rst` (`KVM_SET_USER_MEMORY_REGION(2)`, dirty log / dirty ring, `KVM_CAP_NR_MEMSLOTS`, `guest_memfd`), `linux/Documentation/virt/kvm/locking.rst`, `linux/virt/kvm/kvm_main.c` (memslot 更新语义), `linux/drivers/virtio/virtio_mem.c` (guest 侧行为), `linux/Documentation/driver-api/vfio.rst`, `linux/Documentation/userspace-api/iommufd.rst` | Q5, Q6, Q7, Q8, Q9 |
| 规范 | `specs/virtio-1.4` (virtio-mem, balloon, iommu 章节), `specs/acpi-6.5` (内存热插) | Q7, Q8 |

## 6. 试验台

位置: `vmm` crate 内的 `#[cfg(test)] mod memlab` (`crates/vmm/src/memlab/`), 直接复用 `vmm::kvm`, 不需要依赖规则例外. 被验证的内存抽象本身放在 `crates/memory`, 试验台只负责驱动场景.

- **guest**: 用 `iced-x86` (`vmm` 的 `dev-dependency`) 汇编的小段 x86 代码.
  - 当前使用 32 位平坦保护模式 (经 sregs 直接进入, 关闭分页);
  - 需要访问 4 GiB 以上地址时再按需加入长模式;
  - guest 与外壳通过约定端口的 PIO 握手.
- **外壳**: 在 vCPU 运行期间, 从另一线程变更布局; 另设 Worker 线程模拟设备 DMA.

| 场景 | 内容 | 对应 |
| :--- | :--- | :--- |
| S1 | 静态布局含空洞, guest 跨区域边界访问, 访问空洞产生 MMIO exit; 用纯函数层构造冲突 BAR 与窗口外 BAR 配置, 校验解码集合及其进入 memslot 视图的结果 (不引入设备模型) | Q2, I1, I8 |
| S2 | vCPU 运行中新增区域, guest 握手后访问 (已完成, 见 docs/drafts/memory-findings.md F13) | Q5, Q7, I2, I4 |
| S3 | 移除区域, 同时 Worker 持续 DMA; 分别实现 Q5 的候选方案并比较正确性与代价 (部分完成, 见 docs/drafts/memory-findings.md F9-F12) | Q5, I3 |
| S4 | 替换区域 (delete + create 重叠), 观测过渡期空洞, 检验是否需要抑制 vCPU | Q6 |
| S5 | 开启脏页跟踪, guest 与 Worker 同时写入, 与真值比较并集 | Q9, I5 |
| S6 | 已映射区域上丢弃页面 (memfd 上的 `MADV_REMOVE` / anon 上的 `MADV_DONTNEED`), guest 读到零; 模拟与固定的冲突; 比较 virtio-mem unplug 时 "先丢弃后 DMA unmap" 与 "先 unmap 后丢弃" 的行为差异 (部分完成, 见 docs/drafts/memory-findings.md F4-F8) | Q5, Q8, I7 |
| S7 | 内存图加内容的快照与恢复; 把 memfd 移交给新建 VM, 校验内容 | Q10, I6 |
| S8 | virtio-mem 式的块插拔: 粗粒度动态 slot (已定方向), 实测 slot 粒度, `KVM_X86_QUIRK_SLOT_ZAP_ALL` 开关与指令模拟访问 `KVM_MEMSLOT_INVALID` 的影响 (部分完成, 见 docs/drafts/memory-findings.md F4-F8) | Q6, Q7 |
| S9 | virtio-pmem 作为主图区域 (文件后备, 可只读): 观察其对 DMA 视图, 快照导出与回收协议的影响 | Q1, Q3 |

每个场景都写成自动化测试, 机器始终具备 `/dev/kvm`.

## 7. 形式化产物

- **纯决策层**: 在 `crates/memory` 中用性质测试覆盖 I1, I2, I6. 代码保持简单数据结构与控制流, 便于将来接入 Kani / Verus 等工具.
- **并发协议**: 用 TLA+ 写规约, 并用 TLC 在小规模配置下做模型检查:
  - Q5 发布与回收;
  - Q7 插拔握手;
  - Q9 脏页跟踪开关.

  规约先于对应实现完成.

## 8. 里程碑与决策门

| 里程碑 | 产出 | 决策门 |
| :--- | :--- | :--- |
| M0 调研 (已完成) | `docs/drafts/memory-survey.md` 与 `docs/drafts/memory-survey/` | 已评审 (2026-12-05), 决定见第 0 节 |
| M1 模型草案 (草案已写, 待评审) | 重写 `docs/drafts/memory.md`: 状态, 操作, 视图, 不变量, 决定与理由, 遗留问题 | - |
| M2 原型与试验台 (进行中: `crates/memory` 纯层与外壳最小实现已落地; S1 精简版, S2, S3 部分, S4, S6 与 S8 部分) | `crates/memory` 纯决策层与外壳最小实现, 场景 S1-S9 | 选定回收方案 (Q5, 已完成), virtio-mem slot 粒度 (Q6, 已定) 与 unplug 顺序 (S6) |
| M3 规约 | TLA+ 规约与纯决策层性质测试 | - |
| M4 收敛 | 必要时修订 `docs/crates.md`; 定稿为 `docs/memory.md`; 主线据此推进 first light | - |

## 9. 风险

- **范围膨胀**: 问题清单覆盖到后续里程碑 (VFIO, precopy). 对策: 本轮只要求模型 "能容纳", 实现止于基线.
- **试验台膨胀成第二个 VMM**: 对策: 试验台只放在 `#[cfg(test)]` 中, 不引入设备模型与 API.
- **vm-memory 接口变动** (0.17 到 0.18 的 trait 重命名, 新增 IOMMU 层): 对策: Q4 明确依赖面, 必要时只依赖其中稳定的部分.
- **验证工具未定**: 对策: 先保证规约与性质测试, 工具在 M3 后选择.

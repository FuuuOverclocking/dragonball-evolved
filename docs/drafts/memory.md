# 内存子系统模型 (M1 草案)

> 状态: M1 模型草案 (2026-12-07; 2026-12-08 修订: Q4/Q6/Q11 已定, retire 屏障顺序修正, `crates/memory` 纯决策层与外壳层已实现). 汇总 M0 决定、试验台观测 F1-F13 与 Q4/Q5/Q6/Q11 结论. 取代原 Gemini 辅助草案. 依据: `docs/drafts/memory-research.md`, `docs/drafts/memory-survey.md`, `docs/drafts/memory-findings.md`, `docs/drafts/memory-q5.md`, `docs/specs/q5/`.

## 0. 摘要

- **三层切分**: 内存子系统分为**纯决策层** (不可变数据与纯函数, 零 I/O)、**并发协议层** (TLA+ 规约先于实现) 与**薄外壳层** (OS / KVM 副作用与 `vm-memory` 兼容适配).
- **单一事实来源**: 不可变 `MemoryMap` 内部无冗余 (`backings`、`gpa_ledger`、`slot_ledger`), 所有状态转移返回新值; `virtio-mem` 已插块位图、vIOMMU 映射表与脏页跟踪状态保持独立, 不并入主图.
- **RAM 预留 VA 与 VM 同寿**: guest RAM 默认采用 sealed `memfd` (`F_SEAL_SHRINK`、`F_SEAL_GROW`、`F_SEAL_SEAL`) + `MAP_SHARED`, 按最大容量预留 `PROT_NONE` 虚拟地址区间, 运行期永不 `munmap` RAM (含热拔 DIMM), 回收只做 `fallocate(PUNCH_HOLE, KEEP_SIZE)` 或 `madvise(MADV_REMOVE)` 原地打洞.
- **投影与统一 retire 协议**: KVM memslot、进程内访问视图、无 vIOMMU 的 VFIO/IOMMUFD 映射、vhost-user 区域均建模为投影; 一切区域/块撤销走统一 retire 协议 (发布移除 -> 并行撤销投影与 QSBR 宽限期 -> 宽限期结束后观测租约归零 -> 提交点 -> 应答).
- **访问层与租约类型 (Q4)**: 读写分型 (`GuestReadLease` / `GuestWriteLease`), 不可撤销的启动 RAM 使用零开销 `Static` 租约, 可撤销单元才计数; 写租约严格按 "内核写完 -> 实时读动态开关按实际字节标脏 -> 释租约" 执行, 阻塞/异步 I/O 引擎仅按值接收租约.
- **正确性分层**: 宿主安全 (R1、I3、I7, 不依赖 guest 守约) 由 retire 协议全权兜底; guest 可见语义 (`trigger` 与 `on_violation`) 由各设备协议声明, 基线只需要 `Trap`.
- **混合恢复与交叉验证 (Q11)**: GPA 区间、固定保留区与活跃 memslot ID 由 `primitive` 账本记录重放; 恢复时先经纯函数 `validate_restore` 与设备层交叉验证并签发 `ValidatedRestore` 证明, 派生视图不持久化.
- **当前验证概况**: `crates/primitive` 已有 12 项测试 (含 4 项 `proptest`, 覆盖 I1/I6 及 `Pow2`); `crates/memory` 纯决策层 (零 `unsafe`) 与外壳层 (`SealedMemfd`、`Reservation`、`HostMemory`、生产 QSBR、`DirtyBitmap`、读写租约、`ViewCell` 与 `boot_guest_memory`) 已落地, 含 28 项单元测试 (含 5 项 `proptest`, 覆盖 I1/I2/I6/R2 及几何分槽性质) 与 `shell_retire` 端到端并发压测 (200 轮零重分配), 且纯层已由 `memlab` S2 驱动 KVM 实测 (F13); Q5 retire 协议已完成 TLA+ 8 配置模型检查 (`docs/specs/q5`) 与 S3 实测 (F9-F12); `vmm` 主线接入、`virtio-queue` 短视图适配、Q7 plug 握手、Q9 脏页开启边界与真实 VFIO 实测尚未完成.

## 1. 范围与非目标

对照 `docs/scope.md` §0.1-§0.3:

- **基线实现范围 (first light, `docs/scope.md` §0.1)**: x86-64 KVM, PVH 直接内核启动, 静态 RAM 布局, virtio-pci (`blk` / `console`), 本地快照与恢复, seccomp.
- **模型从第一天起必须容纳 (`docs/scope.md` §0.2)**: 运行期增减布局 (`virtio-mem` 块插拔、ACPI DIMM 热插、balloon 与 free page reporting、`virtio-pmem` 增删、VFIO BAR 映射与重定位); 资源分配记录重放; 状态可序列化且与进程解耦; DMA 映射与固定 (VFIO / IOMMUFD、`virtio-iommu`); 脏页跟踪 (precopy).
- **ACPI 内存热拔注记**: `docs/scope.md` §3 明确 ACPI 内存热插 "不支持热拔". `docs/drafts/memory-q5.md` §9 的 D6 结论仅约束架构不变量: 即便未来扩展 ACPI DIMM 热拔, DIMM 同样位于预留 VA 窗口内, 仅删 memslot + 打洞而不执行运行期 `munmap`.
- **非目标** (模型不得排斥, 本轮不实现, 同 `docs/drafts/memory-research.md` §1): 机密计算 (`guest_memfd`, 模型不依赖别名以保留兼容)、NUMA 策略、postcopy (`userfaultfd`)、性能调优.

## 2. 分层与 crate 落点

依据 `docs/drafts/memory-survey.md` Q12 与 `docs/crates.md` §3 (规则 3: 只有 `vmm` 依赖 `kvm-ioctls` / `kvm-bindings`; 规则 5: `primitive` 零 OS 依赖), 职责切分如下:

| 层 | 内容 | 所在 crate | 验证手段 |
| :--- | :--- | :--- | :--- |
| 纯决策原语 | 强类型地址/ID (`Gpa`、`MemslotId`、`RegionId`、`BackingId` 等)、`Pow2`、闭区间 `AddrRange`、不可变账本 `RangeLedger` / `IdLedger` | `primitive` | `proptest` (已覆盖 I1/I6); 未来 Kani / Verus |
| 纯决策层 | 不可变 `MemoryMap`、宿主/BAR 解码投影、KVM/DMA 视图投影与 diff、静态互斥校验 (VFIO vs balloon)、`RetireState::step` 状态收敛、反序列化交叉校验 | `memory` (纯层) | `proptest` (I1/I2/I6/I8/R2); 未来 Kani / Verus |
| 并发协议层 | Q5 视图发布与 retire 屏障; Q7 异步插拔握手; Q9 脏页跟踪开启/采集/停机边界; vCPU kick 收敛 | `docs/specs/` (TLA+) + 对应外壳实现 | TLA+ / TLC 模型检查 (Q5 已完成) + `memlab` 实测 |
| 内存外壳层 | sealed `memfd` 后备与 `PROT_NONE` 预留、原地打洞与设备 `munmap`、视图原子发布、QSBR 纪元、区域/块租约、`vm-memory 0.18` 薄适配 | `memory` (外壳层) | 单元测试 + `memlab` 集成与压力场景 |
| VMM 外壳层 | KVM memslot ioctl (`set_memslot` / `delete_memslot` / `disable_slot_zap_all`)、KVM 脏页采集、未来 VFIO/IOMMUFD 与 vhost-user IPC 调用、vCPU kick | `vmm` | `memlab` KVM 实测 + 端到端集成测试 |

```mermaid
flowchart LR
    Prim["primitive (Address, AddrRange, Ledgers)"]
    MemPure["memory pure core (MemoryMap, project/diff, RetireState::step)"]
    Proto["TLA+ specs (Q5 retire, Q7 hotplug, Q9 dirty)"]
    MemShell["memory shell (Backing, Reservation, View, QSBR, Lease, vm-memory adapter)"]
    VmmShell["vmm shell (KVM ioctl, VFIO/IOMMUFD, vhost-user, kick)"]

    Prim --> MemPure
    MemPure -->|"pure plans, diffs, actions"| MemShell
    MemPure -->|"SlotOp / DMA diff"| VmmShell
    Proto -->|"ordering and barrier obligations"| MemShell
    Proto -->|"projection revocation order"| VmmShell
    MemShell -->|"HVA, fd, snapshots"| VmmShell
```

## 3. 状态 (事实来源)

### 3.1 组成要素

- **后备 (`Backing`)**:
  - guest RAM 默认使用 sealed `memfd` (`F_SEAL_SHRINK`、`F_SEAL_GROW`、`F_SEAL_SEAL`, 不加 `F_SEAL_WRITE`) 并以 `MAP_SHARED` 映射 (M0 Q3 决定), 同时服务本地快照、热升级 fd 移交、vhost-user 与 IOMMUFD `IOMMU_IOAS_MAP_FILE`.
  - 大小在创建时固定; 不依赖同一后备映射多处 GPA 的别名语义 (保留对 `guest_memfd` 的兼容).
  - **页大小约束 (`docs/drafts/memory-research.md` Q3)**: 正式代码不得硬编码 `4096` 或 `PAGE_SIZE = 0x1000`. 宿主页大小在运行时查询 (如 `sysconf(_SC_PAGESIZE)`); 后备页大小 (例如常规页或 hugetlbfs 2 MiB / 1 GiB) 作为 `Backing` 属性显式记录; guest 架构页粒度作为 `arch` 下的具名常量.
- **虚拟地址预留 (`Reservation`)**:
  - 按最大内存容量预留连续 `PROT_NONE` 虚拟地址区间, 以 `MAP_SHARED | MAP_FIXED` 填入后备, 映射生命周期与 VM 绑定.
  - 全部 RAM (含常规 RAM、`virtio-mem` 与若将来支持的 DIMM) 在运行期永不 `munmap` (D6), 收缩仅靠原地打洞; GPA 与 HVA 的低 21 位 (条件允许时低 30 位) 对齐以保留大页映射 (`docs/drafts/memory-research.md` Q6).
- **区域放置记录 (`Region`)**:
  - 包含 `RegionId`、`RegionKind` (`Ram`、`Dimm`、`VirtioMem`、`Pmem`、`Firmware`)、`AddrRange<Gpa>`、`BackingId` 与后备偏移、访问权限 (`Rw` / `Ro`).
  - `virtio-pmem` 纳入主内存图统一管理 (M0 Q1 决定), 后续在 S9 观察其对 DMA、vhost-user 与回收的影响.
  - **两层地址空间组合 (Q2, H2)**:
    - **宿主放置**: RAM、DIMM、`virtio-mem`、`virtio-pmem`、固件及架构固定保留区均由 VMM 经 `RangeLedger<Gpa, ...>` 分配, 在构造时保证两两不重叠 (I1).
    - **guest 放置 (PCI BAR)**: 独立于宿主放置账本, 由纯函数根据当前配置空间与 ACPI `_CRS` host bridge 窗口计算解码集合 — 窗口外不解码、互相冲突的 BAR 对称排除不解码 (I8), 未解码访问按 PCIe 惯例读全 1、写丢弃; sub-page VFIO BAR 与 BAR 内 MSI-X 陷入暂取最简处理 (全陷入, 不入 memslot, M0 Q2 决定).
- **`virtio-mem` 粒度与位图 (Q6, 已定 2026-12-08; H4)**:
  - 块 < slot < 区域; **slot 默认 `1 GiB`, 允许在高级配置中修改**; 允许最后一个末 slot 小于 `slot_size` (参照 QEMU `virtio-mem.c`, 避免默认值拒绝 `< 1 GiB` 或非 GiB 整数倍区域).
  - KVM memslot ID 在 slot 激活 (首块插入) 时由 `IdLedger<MemslotId, SlotOwner>` 动态分配, 整 slot 拔空并越过 retire 提交点后释放, 活跃绑定作为记录持久化重放 (H4), 不为未插槽提前消耗老内核 509 槽位上限.
  - 已插块位图**唯一归 `virtio-mem` 设备状态 (`VirtioMemState`)**, 不存进 `MemoryMap`; 运行期由 `vmm-main` 将 `MemoryMap` 与各 `virtio-mem` 位图合并投影为不可变 `ViewSnapshot` 原子发布.
  - 纯决策层校验 (`validate_virtio_mem_config`):
    - `block_size` 为非零 2 的幂, 且 `block_size >= max(arch 最小块, host_page_size, backing_page_size)`;
    - `slot_size >= block_size` 且 `slot_size % block_size == 0`;
    - 每个 slot (含末 slot) 长度均为 `64 * host_page_size` 的整数倍 (保证 KVM 脏页位图按 `u64` 字对齐合并);
    - `region_size >= block_size` 且 `region_size % block_size == 0`;
    - 区域基址按 `max(block_size, backing_page_size)` 对齐;
    - 所需 slot 数 `region_size.div_ceil(slot_size)` 不超过可用槽位预算, 超出直接返回 `TooManySlots { needed, budget }`, 不静默改写用户配置.
  - 记账权衡: 在仍处于激活状态的 slot 内 (只要还有至少 1 块已插), guest 违约访问同槽内已拔块会重新触发 EPT 缺页并分配宿主页; 这仅影响本 VM 的内存记账, 由宿主 cgroup 限额兜底, 默认不处理 (亦是保留高级配置允许用户调小 `slot_size` 的理由).
- **x86-64 固定保留区 (Q11)**:
  - 作为架构预留记录写入 `RangeLedger`, 防止任何动态分配落入: 低端引导/EBDA、32-bit PCI/ECAM/IOAPIC/LAPIC 洞、KVM 3 页 TSS 与 1 页 identity map、AMD HyperTransport 保留洞 (`1012 GiB..1 TiB`)、物理地址空间顶部 64 KiB.
- **不可变 `MemoryMap` 与独立状态**:
  - `MemoryMap` 为纯不可变值, 内部无冗余字段, 每次修改返回新 `MemoryMap` 与对应 diff/效果.
  - 以下状态**不在** `MemoryMap` 内: **`virtio-mem` 已插块位图与协议态** (唯一归 `VirtioMemState`)、**PCI BAR 配置空间** (唯一归 `PciDeviceState`)、**vIOMMU 映射表** (由 guest 驱动的独立状态机, H5) 与 **脏页跟踪状态** (Q9, 含跟踪开关与各源脏位图).

### 3.2 纯决策层核心类型 (`crates/memory/src/map.rs`)

以下为已实现的无冗余纯层核心类型 (不硬编码页大小; `BackingSpec` 不含 `id`, `id` 是 `backings` 的键; `RegionKind::VirtioMem { slot_size }` 将槽划分归入内存图, 因为槽粒度直接决定 KVM memslot 投影, 而 `block_size` 与位图归设备状态; `SlotOwner` 暂不含 `DecodedBar`, 待 `pci` crate 落地后补入):

```rust
/// Pure metadata describing a backing object (fd and mmap live in the shell).
/// The backing ID is the key in `MemoryMap::backings` and is not duplicated here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackingSpec {
    pub size: u64,
    pub page_size: Pow2,
    pub kind: BackingKind, // SealedMemfd | File
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RegionKind {
    Ram,
    Dimm,
    /// Slot partitioning belongs to `MemoryMap`; `block_size` and bitmap belong to device state.
    VirtioMem { slot_size: NonZeroU64 },
    Pmem,
    Firmware,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegionRecord {
    pub id: RegionId,
    pub kind: RegionKind,
    pub backing: BackingId,
    pub backing_offset: u64,
    pub access: MemoryAccess, // ReadWrite | ReadOnly
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum GpaEntry {
    ArchReserved(ArchReserveKind),
    /// Range is stored solely as the `RangeLedger` key (never duplicated inside `RegionRecord`).
    Region(RegionRecord),
}

/// Active KVM memslot owner (`DecodedBar` will be added once the `pci` crate lands).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum SlotOwner {
    Region(RegionId),
    VirtioMemSlot { region: RegionId, slot_idx: u32 },
}

/// Zero-redundancy immutable source of truth for host-placed memory and active slot IDs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "RawMemoryMap", into = "RawMemoryMap")]
pub struct MemoryMap {
    backings: BTreeMap<BackingId, BackingSpec>,
    gpa_ledger: RangeLedger<Gpa, GpaEntry>,
    slot_ledger: IdLedger<MemslotId, SlotOwner>,
}
```

`MemoryMap` 内部自洽校验 (仅查外键与边界, 零重复存储):
1. `gpa_ledger` 中每个 `RegionRecord.id` 唯一;
2. 每个 `RegionRecord.backing` 存在于 `backings`, 且 `backing_offset + range.len() <= backing.size`;
3. `slot_ledger` 中每个 `SlotOwner` 引用的 `RegionId` 存在且种类匹配 (`RegionKind::VirtioMem` 只能绑定 `SlotOwner::VirtioMemSlot`, 不可出现 `SlotOwner::Region`).

## 4. 视图 (投影)

所有消费方看到的内存布局都是由 `MemoryMap` (加独立 BAR 解码结果或 vIOMMU 状态) 派生出的视图:

| 视图 | 来源 | 是否纯投影 | 撤销操作 | 完成信号 |
| :--- | :--- | :--- | :--- | :--- |
| KVM memslot | `project_memslots(MemoryMap, DecodedBars)` | 是 | `delete_memslot` (按 `on_violation` 决定, 基线为 `Trap`) | 同步 ioctl 返回 (KVM SRCU 同步完成) |
| 进程内访问视图 | 不可变快照 (`MemoryMap` + `virtio-mem` 位图合并投影) 原子发布 | 是 | 发布不含目标范围的新快照 | 宽限期结束后观测到目标租约计数归零 |
| VFIO / IOMMUFD (无 vIOMMU) | `MemoryMap` 中 RAM + `virtio-mem` 已插块 (按块粒度) | 是 | `IOMMU_IOAS_UNMAP` / `VFIO_IOMMU_UNMAP_DMA` | 同步返回 |
| VFIO / IOMMUFD (有 vIOMMU) | 独立的 `virtio-iommu` 映射表 (H5) | 否 (guest 驱动) | 不强制吊销; 存在映射时拒绝 `virtio-mem` 拔出 (D4) | guest 显式 `UNMAP` 同步返回 |
| vhost-user | 主图可共享区域投影 | 是 | `REM_MEM_REG` | 后端 `REPLY_ACK` 回复 (D5) |
| `io_uring` fixed buffer (若启用) | Worker 按需注册的 RAM/块区段 (长期 pin) | 是 | 拥有 ring 的 Worker 执行 `IORING_REGISTER_BUFFERS_UPDATE` 清空槽位或注销 (停靠的 Worker 也必须响应) | 更新调用返回, 且引用旧槽位的在途请求均已返回 CQE (由宽限期后目标租约归零覆盖) |
| 快照导出视图 | `MemoryMap` + 各后备内容 (跳过未插块) | 是 (Q10 延后) | 不适用 (停机 `Paused` 下只读导出) | 导出提交完成 |

**投影一致 (I2)**: 每次事务提交后, 每一个纯投影视图 (KVM memslot、进程内访问视图、无 vIOMMU 的 DMA 视图、vhost-user 视图、已启用的 `io_uring` fixed buffer) 均与当前 `MemoryMap` (及当前解码 BAR) 的纯函数投影严格一致.

## 5. 操作 (Q7)

| 操作 | 发起者 | 是否等待 guest | 改变的视图 | 顺序概要 | 回滚点 | 与 DMA 固定 |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| 启动布局 | 宿主 (`Configuring`) | 否 | 全部初始视图 | 建后备 -> 注册全部初始 memslot -> 建 irqchip/vCPU -> DMA 映射 | 任一步失败中止启动 | 无动态冲突 |
| ACPI DIMM 热插 | 控制面 | 是 (guest 可忽略) | KVM、访问视图、DMA、vhost-user | 建后备 -> 建投影 -> 发布视图 -> 发 ACPI 通知 | 通知 guest 前逆序回滚 | 无 vIOMMU 时同步 DMA map |
| `virtio-mem` plug | 宿主改目标 -> guest 请求 | 是 (请求由 guest 发起) | 位图、动态 slot、访问视图、DMA | 必要时建动态 slot -> DMA map -> 更新位图并发布 -> 回复 `ACK` | 回复 `ACK` 前逆序回滚并返回 `BUSY` | 无 vIOMMU 时按块粒度 DMA map |
| `virtio-mem` unplug | 宿主改目标 -> guest 请求 | 是 (请求由 guest 发起) | 位图、访问视图、DMA、动态 slot (整 slot 空时) | 检查 vIOMMU (D4) -> 统一 retire -> 打洞 -> 回复 `ACK` | 第 4 步打洞前可回滚并回复 `BUSY` | 先撤销 DMA 投影再打洞 (见下) |
| `balloon` / free page reporting | 宿主目标或 guest 主动上报 | 是 (`inflate`) / guest 发起 | 无拓扑变更 (仅页内容) | 校验无 VFIO 与 `PAGE_POISON` -> 按整宿主页打洞 -> 回复 ack | 丢页前拒绝 | 与 VFIO 静态互斥 (决策层强制) |
| `virtio-pmem` 增删 | 控制面 | 热拔需等待 guest 弹出 | 主图、KVM、访问视图、DMA、vhost-user | 增: 建映射 -> 投影 -> 发布; 删: 排空 `fsync` -> retire -> `munmap` | retire 提交点前可回滚 | 走统一投影撤销后再 `munmap` |
| VFIO BAR 映射/重定位/解除 | guest 写配置空间 / 控制面热拔 | 解除等待热拔弹出 | 解码 BAR 集合、KVM memslot (含可选 P2P DMA) | 纯函数重算解码集 -> diff (删旧建新); 热拔走 retire 后 `munmap` | 控制面失败回滚; guest 写 BAR 按 `Trap` 语义处理 | 非 RAM 后备, 独立走 retire + `munmap` |

### 顺序与策略规则

- **新增偏序 (守卫 I4)**: 后备就绪 -> 外部投影建立 (KVM memslot、DMA map、vhost-user) -> 发布新访问视图 -> 告知 guest. 告知 guest 之前任一步失败必须显式逆序回滚, 局部故障不终止 guest.
- **移除偏序 (守卫 I3、I4、I7、R1)**: 协议承诺点 (`trigger`) -> 统一 retire 协议 (`docs/drafts/memory-q5.md` §6) -> 提交点 (RAM 执行 `PUNCH_HOLE` / `MADV_REMOVE`, 离开的设备映射执行 `munmap`) -> 向 guest 或调用方应答.
- **`virtio-mem` unplug 顺序构造性确定**: 统一 retire 协议将全部外部投影撤销 (含 VFIO / IOMMUFD `UNMAP_DMA`) 置于第 4 步提交点打洞之前, 从而构造性地确定了 **"先撤销 DMA 投影再丢页"** 的顺序, 解决了 `docs/drafts/memory-survey.md` Q7 中 QEMU / Cloud Hypervisor 先 discard 后 unmap 的分歧与 F8 视图分裂隐患 (真实 VFIO 硬件固定下的实测仍待后续验证).
- **`virtio-mem` 协议细节**:
  - 存在 vIOMMU 映射指向待拔块时, 拒绝拔出并向 guest 回复 `VIRTIO_MEM_RESP_BUSY`, 经 `Retiring -> Published` 干净回滚 (D4), 堵住 QEMU vIOMMU 悬空 pin 漏洞.
  - 迁移冻结期对插拔请求回复 `VIRTIO_MEM_RESP_BUSY` (guest 驱动会退避重试), 严禁回复 `ERROR` (会令 Linux 驱动永久 `broken`).
  - 默认要求协商 `VIRTIO_MEM_F_UNPLUGGED_INACCESSIBLE`; 设备复位不得改变已插块状态与内容.
  - 本进程访问未插块时返回错误, 不使用 `mprotect(PROT_NONE)` 诱发 SIGSEGV.
- **`balloon` 约束**: 决策层静态禁止 VFIO 与 `balloon` 共存 (`docs/scope.md` §0.3); 协商 `VIRTIO_BALLOON_F_PAGE_POISON` 且 `poison_val != 0` 时不得清零丢页; 宿主页大于 4 KiB 时仅丢弃被完整覆盖的宿主页; 丢页必须在返回 ack 之前完成; 被 VFIO 或 `io_uring` fixed buffer 长期 pin 的区段, 丢页前必须先撤销对应投影, 否则 pin 住的旧页与 guest 重新访问时拿到的新页会发生视图分裂.
- **后备替换与 `on_violation` (F2/F3, D2)**: KVM 无原地换后备原语, 删建过渡期对活跃 guest 必然可见 (F3: 600/600 轮). 宿主安全与 guest 可见语义分层: 设备通过 `RetireRequest` 声明 `on_violation`, 基线只需要 `Trap` (删 memslot 落入 MMIO exit), `ReadZero` (`MAP_FIXED` 覆盖) 推迟至 DAX / GPU blob / `SHMEM_MAP` 进入范围并解决三项前置问题后再定, `Atomic` (抑制 vCPU) 基线无需求. 跨线程 vCPU kick 协议 (`crates/vmm/src/kvm/kick.rs`) 已在主线就位, 供将来需要抑制 vCPU 或 `Pause` 时使用.
- **与 VMM 生命周期的归属 (`docs/lifecycle.md` §3.2-§3.3)**: `virtio-mem` 目标调整与 `balloon` 属于 "等待 guest" 类 (§3.3), 控制面记录意图即返回; DIMM、`virtio-pmem`、VFIO BAR 的宿主侧映射变更属于 "领域级变更" (§3.2), 保持 `Guest::Running` 不进入整机 `Guest::Busy`, 也不阻塞 `vmm-main` 与 `Pause`.

## 6. 并发协议: retire (摘要)

完整论证、TLA+ 规约与 S3 数据见 `docs/drafts/memory-q5.md` §5-§6 与 `docs/specs/q5/README.md`, 此处仅归纳纳入 M1 模型的接口与规则:

- **QSBR 宽限期 (D1, 2026-12-14 修订)**: 本进程设备 Worker 与按需访问 guest 内存的 `vmm-main` 显式注册为参与者; **基线中 vCPU 线程不注册**, 因为慢路径设备逻辑全部在 `vmm-main` 执行, vCPU 线程从不解引用 guest HVA, 而 guest RAM 访问由 KVM memslot 与内核 SRCU 保护 (未来若引入 vCPU 内直接访问 guest 内存的设备快路径再注册, 并遵守进入 `KVM_RUN` 前 `offline()` 的纪律). Worker 在阻塞等待 `epoll` / `io_uring` 或停靠期间标记为**离线** (不拖延宽限期, F12 测得 `0.000 ms`), `vmm-main` 默认保持离线且仅在限定作用域内短暂在线 (回到顶层 `select!` 或轮询 `poll()` 之前必须已离线); 回到在线态自动加载最新视图, 在线线程在事件循环迭代边界上报静止点.
- **细粒度租约 (Lease)**: 在途异步 I/O (`io_uring` 取消时须保留租约直至 CQE 返回)、virtqueue 环缓存、未来软件 IOMMU 导出等长寿命读者, 须在短临界区内获取目标**区域或块**的租约再退出临界区. **硬规则**: 严禁跨阻塞调用或 `.await` 持有 QSBR 读临界区.
- **异步写者与屏障顺序 (D3, 2026-12-08 修正)**: `vmm-main` 单线程独占写权, 不提供阻塞式 `synchronize`. retire 挂起为 `Retiring` 状态, 外部投影撤销与 QSBR 宽限期可并行等待; **目标租约归零只能在宽限期结束之后观察** (`observe_leases_drained(&GracePeriodPassed, &LeaseCounter)`), 因为宽限期结束前持有旧快照的在线读者仍可合法获取新租约, 此前看到的零计数不稳定 (已由 TLA+ `SplitEarly` 反例与 `SplitOrdered` / `LivenessOrdered` 验证, 见 `docs/specs/q5/README.md`). 三条件均满足后才跨过第 4 步提交点执行打洞或 `munmap`; 提交点之前超时或失败可无损回滚至 `Published`.
- **故障边界与看门狗**: 租约长期未归零走策略超时并回滚 (`BUSY` / 领域错误); QSBR 宽限期卡住说明某线程违约阻塞在短临界区内, 由看门狗检测并上报滞后线程 ID (F12).
- **设备请求与纯决策拆分**: 设备向内存层提交纯数据 Effect `RetireRequest { range, trigger, on_violation }`, 内存层仅依据 `on_violation` 选择 KVM 投影撤销机制. 收敛逻辑写为纯函数 `step(state: RetireState, fact: Fact) -> (RetireState, Vec<Action>)`, 配合 typestate (`Region<Published>` -> `Region<Retiring>` -> `Region<Quiesced>`) 与零大小证明令牌 (`ProjectionsRevoked`、`GracePeriodPassed`、`LeasesDrained`, 其中 `LeasesDrained` 须经 `observe_leases_drained` 在 `GracePeriodPassed` 之后签发) 在编译期守卫提交点顺序 (`docs/drafts/memory-q5.md` §6).
- **内存序注记**: `crates/vmm/src/memlab/qsbr.rs` 中的 QSBR 原型全部使用 `Ordering::SeqCst`, 仅供测试台验证; `crates/memory/src/qsbr.rs` 中的生产实现已落为 `Acquire` / `Release` 配对加冷路径 `online()` / `start_grace()` 的 Dekker `fence(SeqCst)` (模块文档给出完整三项内存序证明与未来 `membarrier` 优化注记).

## 7. 访问层与租约 (Q4, 已定 2026-12-08)

`vm-memory 0.18` 仅作为 `crates/memory` 外壳边缘的薄兼容适配层 (H3): 启动物理视图实现 `GuestMemoryBackend` 满足 `linux-loader 0.14`, 短临界区设备运行视图实现 `GuestMemory` 满足 `virtio-queue 0.18`; 纯决策层绝不引入 `vm-memory` 类型, 且通过 `clippy.toml` 封禁其会误标脏全切片的 4 个 `ReadVolatile`/`Bytes` 方法, 不用其 `AtomicBitmap` 与 `IommuMemory`.

- **实现注记**: `crates/memory` 外壳层已实现 `ViewSnapshot` / `ViewCell` / `RetiredSnapshot` / `ViewGuard<'r>`、`GuestReadLease` / `GuestWriteLease` / `observe_leases_drained`、最小 `DirtyBitmap` 以及 `linux-loader` 启动适配器 `boot_guest_memory` (`MmapRegion::build_raw` 非拥有映射); `ShortView<'r>` (`virtio-queue` 的 `vm_memory::GuestMemory` 适配) 待 `virtio` crate 落地后补入.

### 7.1 访问路径分类

| 访问路径 | 典型场景 | 是否需长租约 | 说明 |
| :--- | :--- | :--- | :--- |
| 短临界区读写 | 队列头尾小结构、avail/used 索引、`virtio-console` 小缓冲 | 否 | 经 `ShortView<'r>` (绑定 `ViewGuard<'r>`) 访问, 事件循环边界 `quiescent()` 退出 |
| 同步阻塞系统调用 | `preadv` / `pwritev` 直通磁盘或网络 fd | 是 | 临界区内取 `'static` 租约后立刻 `offline()`, 再交 I/O 引擎阻塞执行 |
| `io_uring` 异步 I/O | 异步 `virtio-blk` / `virtio-net` 数据段 | 是 | 租约随操作记录托管至 reactor, 取消期保留直至内核返回 CQE |
| virtqueue 环缓存 | 跨循环预解析 desc/avail/used 指针 | 基线不缓存; 后续优化需内嵌租约 | 基线每次迭代在短临界区经快照解析; 后续若缓存须内嵌 `LeaseToken` |
| vIOMMU 翻译后访问 | 启用软件 `virtio-iommu` 后的模拟设备读写 | 短访问否; 阻塞/异步需双层租约 | 同时持有底层区域/块租约与 IOVA 映射条目租约 |

### 7.2 租约类型草图

```rust
/// `!Send + !Sync` critical-section guard borrowing `&mut QsbrReader`, preventing `offline()`
/// or `quiescent()` while short-lived views are alive, and preventing capture across `.await`.
pub struct ViewGuard<'r> { /* ... */ }

/// Short-lived view implementing `vm_memory::GuestMemory` for `virtio-queue`.
pub struct ShortView<'r> { /* ... */ }

/// Zero-overhead for non-retirable boot RAM; counted only for retirable units.
pub enum LeaseToken {
    Static,
    Counted(LeaseCounterRef),
}

/// Owned lease for device-reads-guest (no dirty-tracking obligation; `Send + Sync`).
pub struct GuestReadLease { /* segments: SmallVec<[LeasedSegment; 4]>, leases: SmallVec<[LeaseToken; 2]> */ }

/// Owned lease for device-writes-guest (`Send + !Sync`; carries dirty-marking obligation).
pub struct GuestWriteLease { /* segments, leases, committed: bool */ }

impl GuestWriteLease {
    /// Marks exact `bytes_written` dirty (checking live dirty-tracking switch), then drops leases.
    pub fn finish(mut self, bytes_written: usize) { /* mark prefix dirty -> drop leases */ }
    /// Post-submission error (`-EIO` / `-ECANCELED`): marks full leased range dirty, then drops leases.
    pub fn finish_dirty_all(mut self) { /* mark all dirty -> drop leases */ }
    /// Failed before handing pointers to the kernel: marks 0 bytes dirty, drops leases.
    pub fn abort_untouched(mut self) { /* mark nothing -> drop leases */ }
}

impl Drop for GuestWriteLease {
    fn drop(&mut self) {
        // If not committed: conservatively mark entire leased range dirty to preserve I5,
        // `debug_assert!(std::thread::panicking())`, then drop `leases`.
    }
}
```

### 7.3 规则与边界

1. **不可撤销区域零计数 (`Static`)**: 启动 RAM 按 D6 永不 `munmap`, 且 `docs/scope.md` §3 不支持 ACPI 内存热拔, 因此永远不会被 retire, 其租约使用 `LeaseToken::Static` (零原子计数开销). 仅 `virtio-mem` 块、`virtio-pmem` 与将来可能支持的 DIMM 使用 `Counted`, 且计数实现封装在 `LeaseCounter` 后以便未来无痛切换为分片计数.
2. **标脏与释租约顺序**: 严格遵循 **内核写完 -> 按实际字节标脏 -> 释放租约** (若反序, `Pause` 排空 I/O 后可能在标脏前收割位图, 破坏 I5). 提交前失败标 0 (`abort_untouched`); 已提交出错整段标脏 (`finish_dirty_all`); 未调完成接口直接 `Drop` 亦整段标脏并在 debug 下断言.
3. **动态读取脏页开关**: 标脏必须在 `finish` 时实时读取动态原子脏页开关, 不得像 Firecracker `GuestMemorySliceMut::Untracked` 那样在构造时静态固化, 以兼容 Q9 运行期动态开启 precopy.
4. **`io_uring` 取消保活**: 租约按值移入 reactor 的操作记录, 取消时仅提交 `IORING_OP_ASYNC_CANCEL` 并保留租约直至收到 CQE (参照 crosvm `UringReactor`), 再统一回调 `finish` / `finish_dirty_all`.
5. **从 API 隔离临界区与阻塞 I/O**: `ViewGuard` 的 `!Send` 能阻止跨 `.await` 且借用 `&mut QsbrReader` 能阻止临界区内 `offline()`, 但语言类型无法拦截在临界区内直接调阻塞 syscall. 因此阻塞/异步 I/O 引擎接口**只按值接收租约, 不接收 `ViewGuard`** (owned-buffer 风格: 提交时交出租约, 完成时归还 `(lease, Result<usize>)`), 令 "在临界区内直调阻塞 I/O" 在 API 上写不出来; 违约阻塞仍由看门狗检测兜底 (F12).
6. **P3 与 P2 职责分离**: 租约负责 P3 (防打洞或 `munmap`); RAM 指针有效性 (P2) 由 `Reservation` 与 VM 同寿保证. VM 销毁时通过字段与所有权析构序保证 "I/O 引擎先排空 CQE, `Reservation` 后释放". `unsafe` 仅收敛在 `crates/memory` 外壳与底层 I/O 引擎封装, 业务设备代码零 `unsafe`.
7. **错误隔离与基线策略**: 访问未映射区或未插 `virtio-mem` 块返回 `Err`, 绝不依赖 `PROT_NONE` SIGSEGV; 租约本身是正确性机制, 同步 `preadv` 亦需持租约, 故**不以 bounce buffer 作为基线**.
8. **后续性能优化与 vIOMMU 扩展**: 性能项 (per-worker 分片计数、内嵌 `LeaseToken` 的 ring 预解析缓存与局部批量标脏) 留作后续工作. 启用软件 `virtio-iommu` 时, 模拟设备阻塞/异步 I/O 需同时持有底层区域/块租约与 IOVA 映射条目租约, `virtio-iommu` `UNMAP` 异步等待该映射租约归零后再应答 guest (避免 crosvm `BasicMemoryMapper` 单客户端挂死队列).

## 8. 脏页跟踪 (Q9)

- **已定 (M0 决定, `docs/drafts/memory-research.md` §0 与 Q9)**:
  - KVM 侧默认采用 `KVM_CAP_MANUAL_DIRTY_LOG_PROTECT2` (绝不使用有内核缺陷的 v1), 读页之前必须先调用 `KVM_CLEAR_DIRTY_LOG` 重保护并刷远端 TLB.
  - KVM dirty ring 作为创建 vCPU 前的静态配置开关 (x86 上与 dirty bitmap 互斥, 读 ring 前须 kick vCPU 刷 Intel PML).
  - **并集与完整性 (I5)**: 合并 KVM、VMM 用户态写入、vhost-user 日志与未来 VFIO 硬件日志; 停机收尾须先停 vCPU 并排空全部异步/外部 I/O 再做最终采集; 快照写盘失败须写回脏位防止丢页.
  - **迁移期冻结布局**: 因 KVM 删除被跟踪 memslot 会直接释放脏位图丢失未采集写入, 在纯决策层状态机中统一冻结一切拓扑与 `virtio-mem` 位图变更 (`virtio-mem` 统一回复 `BUSY`).
- **开放问题**:
  - 动态开启脏页跟踪时, 已持有 `VolatileSlice` 或正在进行的 VMM 用户态写入如何与首轮全量扫描衔接 (计划用 TLA+ 规约并发边界)?
  - 自定义用户态脏页位图 (带原子使能开关与按 word 合并 `fetch_or`) 的精确内存序与接口设计.

## 9. 资源记录、混合恢复与交叉验证 (Q11, H4, I6, 已定 2026-12-08)

采用**混合策略**: `MemoryMap` 内部零冗余, 跨层事实各归唯一所有者, 恢复时通过纯函数与设备层交叉验证.

### 9.1 唯一所有者与持久化划分

| 事实类别 | 唯一所有者 | 是否持久化 | 恢复方式 |
| :--- | :--- | :--- | :--- |
| 架构固定保留区、宿主放置区域 | `MemoryMap` (`gpa_ledger`) | 是 | 经 `RangeLedger::replay` 精确重放 (I1/I6) |
| 后备元数据 (`BackingSpec`) | `MemoryMap` (`backings`) | 是 | 反序列化校验; 外壳按规格重建/接收 fd 与 `Reservation` |
| 活跃 KVM memslot ID 绑定 | `MemoryMap` (`slot_ledger`) | 是 | 经 `IdLedger::replay` 精确重放 (H4) |
| `virtio-mem` 位图、块/槽粒度与协议态 | `VirtioMemState` (设备层) | 是 | 反序列化并与 `MemoryMap` 交叉验证 |
| PCI BAR 配置空间 / `virtio-pmem` / vIOMMU 映射表 | 各自设备状态 | 是 | 反序列化并与 `MemoryMap` 交叉验证 |
| 解码 BAR 集合 (`DecodedBars`)、memslot 投影、`ViewSnapshot` | 派生值 | **否** | 恢复时纯函数重算 (I8/I2) |

### 9.2 纯函数交叉验证与恢复偏序

```rust
/// Unforgeable proof token produced only after cross-layer restore validation succeeds.
pub struct ValidatedRestore(());

pub fn validate_restore(
    input: &RestoreValidationInput<'_>,
) -> Result<ValidatedRestore, RestoreValidationError>;
```

- **前置门槛**: 外壳在 `Vmm::Importing` 阶段必须先拿到 `ValidatedRestore` 证明令牌, 才允许打开文件、执行 `mmap` 或下发 KVM ioctl; 校验失败直接中止恢复, 零 OS 副作用残留.
- **交叉校验项**:
  1. **VFIO / balloon 互斥 (I7)**: 二者同时存在直接拒绝.
  2. **`virtio-mem` <-> `MemoryMap`**: 与 `RegionKind::VirtioMem` 一对一对应, 满足 §3.1 全部粒度与对齐规则, 且 `slot_ledger` 中属于该区域的活跃 `VirtioMemSlot` 集合必须精确等于 `plugged_blocks` 非空槽集合.
  3. **重算 `DecodedBars` <-> `MemoryMap`**: 落在 host bridge 窗口内且与 `gpa_ledger` 互不重叠 (I8), 活跃 `SlotOwner::DecodedBar` 一致; `virtio-pmem` 与 `RegionKind::Pmem` 一对一对应.
  4. **vIOMMU 目标合法**: 所有 IOVA 映射目标 GPA 落在合法且已插入 RAM 内 (与 D4 一致).
  5. **总槽位上限**: `slot_ledger.len() <= max_memslots`.
  6. **快照不变量 (`Paused` 无 `Retiring`)**: 进入 `Paused` 前一切 retire 必须已回滚或完成; 恢复输入中若出现任何在途 `Retiring` 状态, `validate_restore` 直接拒绝.
- **恢复偏序 (`docs/drafts/memory-survey.md` Q10)**: 反序列化并 `validate_restore` -> 重建/接收后备映射 -> 在创建 irqchip / vCPU 之前集中注册全部初始 memslot (规避 Linux 6.18+ SRCU 延迟) -> 恢复 vCPU/KVM 状态 -> 恢复设备与 DMA 映射 -> 停在 `Paused`.

## 10. 不变量与验证状态

| 编号 | 表述 | 类别 | 当前验证状态 |
| :--- | :--- | :--- | :--- |
| **I1** | 不重叠: 内存图中区域两两不重叠且落在合法窗口内 | 纯数据 | `crates/primitive` 与 `crates/memory` 已有性质测试 (`proptest`) |
| **I2** | 投影一致: 每次事务提交后, 各纯投影视图等于 `MemoryMap` 的投影 | 纯数据 | `crates/memory` 已有性质测试 (`proptest`, `diff_and_apply_preserve_projection_consistency`) 并经 S2 (F13) 验证 |
| **I3** | 无悬挂访问: 任何访问者不会经由视图访问已 `munmap` 的宿主内存 | 并发协议 + 构造 | Q5 retire 模型下经 TLC 检查 (`docs/specs/q5`, 与 R1 同谓词) + S3 实测; RAM 靠 D6 从构造上消除运行期 `munmap` |
| **I4** | guest 可见顺序: 告知存在的区域已就绪; 拔出确认前后撤销与应答满足偏序 | 并发协议 | 移除侧已在 Q5 TLA+ (`I4_AckOrder`) 经 TLC 检查; 新增侧 (Q7 plug 握手) 尚未规约 |
| **I5** | 脏页完整: 跟踪期间每次写入被至少一个来源记录 | 并发协议 | 写租约固定 "写完 -> 实时读开关标脏 -> 释租约" 顺序 (§7); 计划在 Q9 TLA+ 规约与 S5 实测中覆盖 |
| **I6** | 重放一致: 恢复重放得到的内存图与账本和快照时等价 (且与记录顺序无关) | 纯数据 | `crates/primitive` 与 `crates/memory` 已有性质测试 (Serde 往返 + 损坏快照拒绝 + `validate_restore` 交叉校验) |
| **I7** | 固定约束: 被 DMA 固定的页面不会被丢弃或回收 | 纯数据 + 协议 | `validate_restore` 已覆静态互斥; 动态 retire 侧已在 Q5 TLA+ (`I7_NoDiscardWhilePinned`) 与 S3b (F10) 验证; 真实 VFIO 实测待做 |
| **I8** | BAR 解码顺序无关: 解码集仅由当前配置空间与桥窗口决定, 互不重叠且不碰宿主区 | 纯数据 | 计划随 `pci` / `memory` 纯层以 `proptest` 覆盖 |
| **R1** | 提交点之后不可见: 执行打洞或 `munmap` 时任何投影、在线读者与租约均不可达 | 并发协议 | Q5 TLA+ 8 配置经 TLC 检查 (含 `SplitEarly` 反例与 `SplitOrdered` 通过, `docs/specs/q5`) + S3a/S3b 实测 (F9/F10) |
| **R2** | 回滚安全: 提交点前 `Retiring -> Published` 回滚无数据丢失与投影残留 | 纯数据 + 协议 | Q5 TLA+ (`R2_IntactBeforeCommit`, `PublishedConsistent`) 经 TLC 检查; `crates/memory` 已有性质测试 (`proptest`) |
| **R3** | 活性: 公平性假设下每次未取消的 retire 最终抵达 `Discarded` | 并发协议 | Q5 TLA+ `Liveness.cfg` 与 `LivenessOrdered.cfg` (`AllowRollback=FALSE`) 经 TLC 检查通过 |

## 11. 环境公理 (内核事实)

以下内核行为已由调研或 `memlab` 实测确认, 作为模型与 TLA+ 规约的环境公理与外壳义务. **局限**: 所有 F1-F12 实测均来自单一主机与内核 (`Linux 7.0.0-44-generic`, `CONFIG_HZ=1000`, `Intel(R) Xeon(R) 6982P-C`, `shmem_enabled = never`).

| 环境公理 / 事实 | 来源 | 对模型与外壳的约束 |
| :--- | :--- | :--- |
| 相邻 memslot 可映射倒序文件偏移, 非对齐跨槽访问正常, 空洞陷入 MMIO | F1 | memslot 投影可建模为互不相交的 `(GpaRange -> BackingOffset)` 集合 |
| KVM 不支持原地更换 `userspace_addr` (`EINVAL`), 禁止重叠槽 (`EEXIST`); `delete + set` 过渡空洞 600/600 轮对活跃 guest 可见 | F2, F3 | 无原子替换动作; 替换须拆两步并按设备 `on_violation` 处理 (D2) |
| 开启默认 `KVM_X86_QUIRK_SLOT_ZAP_ALL` 删无关 2 MiB 槽耗 `1.78-1.79 ms` 且令 256 MiB 重扫飙至 `85.6-93.5 ms`; 关闭后降至 `20.4-21.2 us` 与 `0.56-0.75 ms` | F4 | 外壳创建 VM 时在 `NoIrqchip` 态默认调用 `disable_slot_zap_all()` |
| `KVM_CAP_NR_MEMSLOTS = 32764`; `N = 1..509` 时 `set` (`7.6-9.4 us`) 与 `delete` (`13.6-13.8 us`) 中位数平坦 | F5 | 现代内核数百动态槽无控制面线性退化; 仅需兼顾老内核 509 上限 |
| 已映射 sealed `memfd` (`MAP_SHARED`) 上 `PUNCH_HOLE` 与 `MADV_REMOVE` 等价: 立即释放页、同步清零 guest EPT 与宿主视图、可重分配 | F6 | H1 原地打洞机制在 memfd 后备上成立 |
| `MADV_DONTNEED` 对 `MAP_SHARED` `memfd` 无效 (既不释放也不清零) | F7 | 严禁对共享 memfd 使用 `MADV_DONTNEED`, 必须用 `PUNCH_HOLE` / `MADV_REMOVE` |
| 内核打洞不拦截 `vmsplice` 页引用持有者, 产生静默 CPU/DMA 视图分裂 | F8 | 内核不兜底 I7; VMM 协议层必须在打洞前完成全部 DMA 撤销与租约排空 |
| KVM `delete_memslot` 内部执行两阶段 SRCU 同步与 TLB 刷新 | `memory-q5.md` §2 | 同步 ioctl 返回即等价于 KVM 投影撤销完成信号 |
| Linux 6.18+ 在 `irqchip` / `PIT2` / `ioeventfd` 之后首次更新 memslot 即使零读者也阻塞 2~3 个 jiffies | `memory-research.md` §0, `memory-survey.md` 附 2 | `KvmVm<NoIrqchip>` 先集中注册初始 memslot, 再 `create_irqchip`, 最后 `create_vcpu` |

## 12. 模块结构

`crates/memory` 目录结构 (遵循 `.references/rustguide.md` 叶子按职责命名, 零 `kvm-ioctls` / `kvm-bindings` 依赖; 纯决策层零 `unsafe`, 外壳层最小实现均已落地):

```text
crates/memory/src/
├── lib.rs          # [已实现] 模块声明与公共重导出 (`RegionId`、`BackingId`、`Pow2` 已归入 `crates/primitive`)
├── map.rs          # [已实现] 纯层: BackingSpec, GpaEntry, RegionRecord, SlotOwner, MemoryMap
├── geometry.rs     # [已实现] 纯层: DEFAULT_SLOT_SIZE, validate_virtio_mem_config, VirtioMemGeometry, slot_range/slot_count
├── project.rs      # [已实现] 纯层: MemslotSpec, project_memslots, diff_memslots, apply_memslot_diff
├── retire.rs       # [已实现] 纯层: RetireRequest, RetireState, Fact, Action, begin(), step()
├── validate.rs     # [已实现] 纯层: VirtioMemRestoreView, RestoreValidationInput, ValidatedRestore, validate_restore
├── backing.rs      # [已实现] 外壳: host_page_size, SealedMemfd, punch_hole, ShellError
├── reservation.rs  # [已实现] 外壳: 1 GiB 对齐 PROT_NONE Reservation (HVA = base + GPA)
├── host.rs         # [已实现] 外壳: HostMemory (P2 析构序契约, D6 禁止运行期 RAM unmap)
├── qsbr.rs         # [已实现] 外壳: 生产 QSBR (typestate QsbrReader / OnlineReader, 非阻塞 poll, 内存序证明)
├── dirty.rs        # [已实现] 外壳: 最小原子 DirtyBitmap (带动态使能开关; Q9 开启边界待 TLA+ 规约)
├── lease.rs        # [已实现] 外壳: LeaseCounter, LeaseTable, observe_leases_drained, GuestReadLease, GuestWriteLease
├── view.rs         # [已实现] 外壳: ViewSnapshot, ViewCell, RetiredSnapshot, ViewGuard<'r>, AccessError
└── adapter.rs      # [已实现] 外壳: boot_guest_memory (vm-memory 0.18 非拥有启动适配; virtio-queue 短视图待 virtio crate)
```

注: `docs/crates.md` §2 中 `memory` 行目前仍写为 "纯数据 `MemoryPlan` 及其 diff", 将在 M4 收敛阶段统一修订, 本轮不修改 `docs/crates.md`.

## 13. 与旧草案的差异

原 `docs/drafts/memory.md` (Gemini 辅助草案) 在 M0 调研、F1-F12 观测与 Q4/Q5/Q6/Q11 定案后有以下实质变化:

| 主题 | 旧草案 | 本 M1 草案 | 变更依据 |
| :--- | :--- | :--- | :--- |
| 重叠槽替换 | `MemoryTxPlan::requires_vcpu_inhibit` 全局强制抑制 vCPU | 宿主安全与 guest 语义分层; 设备声明 `on_violation` (基线只需 `Trap`) | F2/F3, `memory-q5.md` §5.7, D2 |
| 移除顺序 | 删 memslot -> 发布移除 -> 旧快照引用归零后 `munmap` | 统一 retire 协议: 发布移除 -> 并行撤销投影与 QSBR 宽限期 -> 宽限期后观测租约归零 -> 提交点 -> 应答 | `memory-q5.md` §6, TLA+ 8 配置与 S3 (F9/F10) |
| RAM 释放方式 | `HostBacking::Drop` 通用执行 `munmap` | RAM (含热拔 DIMM) 预留 VA 与 VM 同寿, 永不运行期 `munmap`, 只原地打洞; 仅独立设备映射在 retire 后 `munmap` | 四大 VMM 4/4 共识, F6, D6 |
| 读者视图保活 | `GuestMemorySnapshot` 依赖 `Arc` 引用计数保活 | QSBR 宽限期 (短临界区) + `GuestReadLease` / `GuestWriteLease` (`Static` 零计数 + 可撤销单元计数) | S3c (F11: `arc_clone` 16 核退化至 `1766-1929 ns`, `arc_swap_load` 无 P3 屏障, QSBR 稳定 `8.1 ns`), D1, Q4 |

**保留的思想**: 纯函数 diff 产出有序 memslot 操作 (`deletes` 严格先于 `creates`)、`KVM_MR_FLAGS_ONLY` 单独归类、以及绝不把 `VmFd` 塞进后备 `Drop` (`vmm` 外壳独占 KVM ioctl).

## 14. 遗留问题

以下后续工作项与未探测项留待后续里程碑推进:

1. **Q4 性能优化后续项**: 租约计数升级为 per-worker 128B 对齐分片计数, 以及内嵌 `LeaseToken` 的 virtqueue ring 预解析缓存与局部批量标脏.
2. **活跃 slot 内违约访问的记账放大**: 1 GiB 槽内只要还有已插块, 违约 guest 访问同槽内已拔块会重新分配宿主页 (由 cgroup 限额兜底, 默认不处理, 可经高级配置调小 `slot_size`).
3. **Q9 脏页跟踪开启边界**: 计划用 TLA+ 规约动态开启边界 (须覆盖 `GuestWriteLease::finish` 实时读取动态原子脏页开关的并发交错) 与自定义用户态脏页位图设计.
4. **Q10 快照、迁移与热升级**: 已在 M0 延后 (单内存文件 vs 按后备分文件、稀疏导出细节、CoW/热升级协议).
5. **Q7 新增侧与试验台场景**: Q7 plug 握手 TLA+ 规约、S5 (脏页并集)、S7 (快照恢复与 memfd 移交)、S9 (`virtio-pmem` 对 DMA/vhost-user/retire 的影响).
6. **尚未探测的内核行为 (`docs/drafts/memory-findings.md` 尚未探测)**: KVM 指令模拟路径遇 `KVM_MEMSLOT_INVALID`; 真实 `FOLL_PIN | FOLL_LONGTERM` (`io_uring` registered buffer / VFIO) 与打洞交互; 接入 VFIO 后两种 unplug 顺序实测对比.
7. **`ReadZero` 前置问题**: 未来支持 DAX / GPU blob / `SHMEM_MAP` 前, 须先解决只读匿名 `MAP_FIXED` 写访问导致 `KVM_RUN` 返回 `-EFAULT`、VMA 切分撞上 `max_map_count` 以及与其他投影 retire 配合三项问题.
8. **`virtio-queue` 短视图与后备扩展**: 待 `virtio` crate 落地后补入 `ShortView<'r>` 的 `vm_memory::GuestMemory` 适配; 后续按需支持 `File` 与 hugetlbfs 后备.
9. **`docs/crates.md` 修订**: 待 M4 收敛时同步更新 `memory` crate 的职责描述.
10. **guest 内存布局的归属**: 布局与体系结构和机型都相关 (例如 x86-64 的 32 位 MMIO 空洞, 超过约 3 GiB 的内存要放到 4 GiB 以上), 以后需要一个专门的模块负责. 目前由 `crates/vmm/src/machine/build.rs` 处理.

## 15. 下一步

`crates/memory` 纯决策层与外壳层最小实现均已落地. 下一步推进方向: 补齐 Q7 plug 握手与 Q9 脏页开启边界的 TLA+ 规约, 并将 `crates/memory` 接入 `vmm` 主线 (配合 `linux-loader` 启动与后续 `virtio` 设备访问).

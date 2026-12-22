# PCI: BAR 重编址与 MSI-X 中断路由 (草案)

> 状态: 草案. 拆分自原 `docs/drafts/crates.md` (切面 1, 2), 参考 PCIe 7.1, Linux KVM ABI 与 QEMU, Cloud Hypervisor, Firecracker 源码, 结论未经原型验证.
>
> 前置: `threading.md` (快慢路径与 Effect 上报).

## 1. 模块落点

```text
crates/pci/src/
├── ecam.rs     # EcamAddress::decode
├── bar.rs      # BarSpec, BarKind, BarRegister
├── config.rs   # PciConfigSpace, PciConfigEffect
└── msix.rs     # MsixTable, MsixControlChange, MsixVectorTransition

crates/vmm/src/decision/routing.rs   # MmioRouteView, IoeventfdView/Diff, GsiRouteView/GsiSyncPlan (纯函数)
```

`pci` 负责: ECAM 解码, 4KB 配置空间, 按寄存器 `wmask` 的 BAR 写入与 `active_bar_mappings()` 有效地址投影 (`MSE=0` 卸载, 全 1 sizing 拦截, 64-bit 防撕裂), `MsixTable` 纯状态机 (`MsixVectorTransition` 与 PBA 轮询辅助).

## 2. ECAM BAR / `MSE` -> 路由投影与 `KVM_IOEVENTFD` 动态重绑

数据流:
`vCPU (KVM_EXIT_MMIO) -> vmm-main (EcamAddress::decode) -> pci::PciConfigSpace::write_config -> PciConfigEffect -> vmm::decision::routing (重新投影 MmioRouteView & IoeventfdView 并求 Diff) -> vmm::kvm::KvmVm (先 DEASSIGN 后 ASSIGN)`

```rust
// crates/pci
pub struct PciConfigEffect {
    pub bar_mapping_changed: bool,
    pub msix_ctrl_change: Option<MsixControlChange>,
    pub bus_master_changed: Option<bool>,
    pub vendor_cap_write: Option<VendorCapWrite>,
}

impl PciConfigSpace {
    /// Applies a guest write with per-register wmask (handling BAR sizing & 64-bit split writes).
    pub fn write_config(&mut self, offset: u16, data: &[u8]) -> PciConfigEffect;

    /// Pure projection of currently decoded BAR GPA ranges.
    /// Returns all `None` whenever Command.MSE == 0, and filters sizing probes / 0 / overflow.
    pub fn active_bar_mappings(&self) -> [Option<GpaRange>; 6];
}

// crates/virtio
pub struct IoeventfdSpec {
    pub queue: QueueIndex,
    pub addr: Gpa,
    /// `None` => len=0, NoDatamatch (uses KVM_FAST_MMIO_BUS when notify_off_multiplier >= 4).
    pub datamatch: Option<(u32, u64)>,
}

impl VirtioPciTransport {
    /// Declares doorbell ioeventfds derived purely from the current active BAR0 base.
    /// Returns empty when BAR0 is unmapped (MSE=0) or device is not active.
    pub fn desired_ioeventfds(&self, bar0: Option<GpaRange>) -> Vec<IoeventfdSpec>;
}

// crates/vmm/src/decision/routing.rs (pure functions)
pub struct IoeventfdDiff {
    /// Must be submitted to KVM_IOEVENTFD(DEASSIGN) strictly before `assign`.
    pub deassign: Vec<IoeventfdKey>,
    pub assign: Vec<IoeventfdKey>,
}

pub fn diff_ioeventfds(old: &IoeventfdView, new: &IoeventfdView) -> IoeventfdDiff;
```

关键不变量:
- `MSE` 从 `1 -> 0` 时 `active_bar_mappings()` 全为 `None`, `diff_ioeventfds` 自动产生全量 `deassign` 并撤出 `MmioRouteView`, 天然支持双设备互换 BAR 且遵循 PCIe 7.1 §7.5.1.1.3.
- `DEASSIGN` 始终记录与 `ASSIGN` 完全一致的五元组 `(bus, device_id, queue, addr, datamatch)`, 杜绝 `-ENOENT` 幽灵残留与 `-EEXIST` 冲突.
- `MSE == 0` 期间若 guest 通过 virtio `PCI_CFG` 窗口写 Notify, `write_config` 上报 `vendor_cap_write`, 由 `vmm-main` 转发至设备软件写队列 `EventFd`.

## 3. BAR MMIO MSI-X 表改写 -> `KVM_SET_GSI_ROUTING` 与 PBA 懒轮询同步

数据流:
- 写 Table / 写 ECAM Message Control: `pci::MsixTable -> Vec<MsixVectorTransition> -> vmm::decision::routing::apply_msix_transitions (批处理更新全 VM GsiRouteView, 保留前 24 条 in-kernel IRQChip 路由) -> KvmVm`
- 读 PBA: `pci::MsixTable::pba_masked_vectors_in_range -> vmm 外壳非阻塞 poll 对应已解绑 EventFd -> msix.set_pending(vec) -> msix.read_pba`

```rust
// crates/pci
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MsixVectorTransition {
    /// Effective mask flipped false -> true: shell MUST KVM_IRQFD(DEASSIGN).
    Masked { vector: MsiVector },
    /// Effective mask flipped true -> false:
    /// shell MUST (1) KVM_SET_GSI_ROUTING, (2) KVM_IRQFD(ASSIGN), (3) if was_pending -> KVM_SIGNAL_MSI.
    Unmasked {
        vector: MsiVector,
        message: MsiMessage,
        was_pending: bool,
    },
    /// Address/data updated while unmasked (spec-discouraged guest behavior; still sync route).
    Remapped {
        vector: MsiVector,
        message: MsiMessage,
    },
}

impl MsixTable {
    pub fn write_table(&mut self, offset: u64, data: &[u8]) -> Vec<MsixVectorTransition>;
    pub fn apply_control_change(&mut self, change: MsixControlChange) -> Vec<MsixVectorTransition>;
    /// Lists effectively masked vectors overlapping a PBA read range so shell can poll EventFds.
    pub fn pba_masked_vectors_in_range(&self, offset: u64, len: usize) -> Vec<MsiVector>;
    pub fn set_pending(&mut self, vector: MsiVector);
    pub fn read_pba(&self, offset: u64, out: &mut [u8]);
}

// crates/vmm/src/decision/routing.rs (pure)
pub struct GsiSyncPlan {
    pub deassign_irqfds: Vec<(DeviceId, MsiVector, Gsi)>,
    /// Full VM routing snapshot (legacy IRQChip 0..24 + all active MSI-X routes), if changed.
    pub commit_routing_table: Option<Vec<GsiRouteEntry>>,
    pub assign_irqfds: Vec<(DeviceId, MsiVector, Gsi)>,
    pub signal_pending_msi: Vec<MsiMessage>,
}
```

关键不变量:
- Worker 线程只持裸 `EventFd` 写端, 数据面零锁; Mask 时通过 `KVM_IRQFD_FLAG_DEASSIGN` 切断直通, 中断安全积压在 `eventfd` 计数器内.
- Function Mask 切换产生的所有向量跃迁在 `GsiSyncPlan` 中合并为**单次 `KVM_SET_GSI_ROUTING`**, 避免 N 次内核 `synchronize_srcu_expedited`.
- `GsiRouteView` 永久保留前 24 条 Full in-kernel IRQChip (PIC/IOAPIC) 静态路由, 确保全量提交绝不误抹传统串口 (`GSI 4`) 与 ACPI SCI 中断.

## 4. 待验证性质

`pci` + `vmm::decision::routing`: 随机 ECAM BAR 64-bit 拆写 / 全 1 sizing / `MSE` 翻转 / MSI-X mask 翻转序列测试, 证明:

- `IoeventfdDiff` 与 `GsiSyncPlan` 增量应用后与全量投影视图严格等价.
- `DEASSIGN` 严格先于 `ASSIGN`.
- unmasked -> masked 必产出 `Masked` 跃迁.

## 5. 拓扑与身份 (2026-12-21)

### 5.1 拓扑

直通的板卡大多是 PCIe Endpoint, 不是 RCiEP, 物理上接在根端口下面. 把它们直接放到总线 0 会丢失功能:

- QEMU 会把这样的 Endpoint 改写成 RCiEP, 并清空链路寄存器 (`hw/vfio/pci-caps.c`).
- Linux 不允许 RCiEP 使用原子操作 (`pci_enable_atomic_ops_to_root`), 部分 GPU 计算栈依赖它.
- AER, 链路状态与 `pciehp` 热插拔都由根端口提供.

因此采用两层拓扑:

| 位置 | 放什么 |
| :--- | :--- |
| 总线 0 | 主桥, 根端口, 启动时就有且不热插拔的 virtio 设备 (作为 RCiEP) |
| 根端口之后 | 直通设备与可热插拔的设备, 每个端口一个设备 |

- 总线数为 1 加上根端口数. 没有直通与热插拔的 VM 没有根端口, 不付额外代价 (`slow-exit.md` §3.6).
- 基线只有一个 segment, 不实现 PCIe switch. 身份与路由按多 segment 和任意层数的桥设计, 以后加入时不需要改.
- 热插拔用 ACPI-GED (`docs/scope.md` §4) 还是根端口自带的 `pciehp`, 二者只能选一个: Linux 的 `acpiphp` 会跳过启用了 `pciehp` 的端口. 留到热插拔里程碑决定, 那时还要确定为空端口预留多大的内存窗口, 因为 Linux 默认只留 2 MiB, 不够大 BAR 的板卡使用.

### 5.2 总线号由 guest 决定

根端口的次级总线号是 guest 可写的寄存器, 所以 **BDF 不是稳定的身份**:

- 分配记录与快照用路径标识一个 function: segment 加上从总线 0 起逐级的 (设备号, 功能号) 列表. 总线 0 上的设备列表长度为 1, 根端口之后的设备长度为 2. 这些由 VMM 分配, 不会变.
- BDF 由路径和各级桥的当前寄存器算出, 只用于解码 ECAM 访问和生成 requester ID. `docs/scope.md` §0.2 中 "BDF 作为数据记录" 指的是路径.
- 总线号可能暂时无效或重复 (枚举过程中就会出现). 解码必须对任意寄存器值都有确定结果: 按端口顺序取第一个匹配, 没有匹配就返回全 1.

### 5.3 BAR 是否生效

BAR 生效需要同时满足:

- 自己的 `MSE` 为 1, 且处于 D0;
- 路径上每个桥的 `MSE` 为 1, 没有处于 Secondary Bus Reset;
- 地址落在每个桥的内存窗口内. 桥有两个内存窗口: 32 位不可预取窗口, 以及可以是 64 位的可预取窗口.

§2 的 `active_bar_mappings()` 只看设备自己, 需要再与桥的状态求交. 所以写桥的寄存器也可能改变下游设备的 ioeventfd 与 memslot. 同理, 设备能否发起 DMA 与 MSI 取决于自己和每个上级桥的 Bus Master Enable.

## 6. 配置访问只用 ECAM (2026-12-21)

基线不实现 0xcf8/0xcfc. 已在我们的 VMM 上用最小 PCI 模型验证: Linux 6.6, 6.9 与 7.4-rc5 只靠 ECAM 都能枚举 16 个根端口与其后的设备, 并分配总线号, 桥窗口与 BAR.

- **DSDT 必须用 `PNP0C02` 设备保留 ECAM 区间.** 实测 Linux 6.6 与 6.9: 有这项保留时, 枚举与资源分配都正常; 没有时, 内核报 "System does not support PCI", 一个设备也找不到. 6.10 起 (`199f968f1484`) 没有保留也能工作, 但我们支持 6.6+, 所以不能省.
- **6.10 之前的内核会打印一行 "PCI: Fatal: No config space access function found".** 这是早期检查没有通过, 加载 DSDT 之后会再试一次并成功, 可以忽略. 因此 DSDT 在加载时不能访问 PCI 配置空间.
- **ECAM 必须放在 4 GiB 以下.** 我们不提供 SMBIOS, Linux 读不到 BIOS 年份, 会拒绝 4 GiB 以上的 ECAM (`acpi_mcfg_valid_entry`). 它也不能与主桥 `_CRS` 的内存窗口重叠.
- **仍有约 140 次对 0xcf8/0xcfc 的探测**, 由未认领端口的默认行为应答, 不需要处理.
- **UEFI**: OVMF 的 PEI 阶段多数平台通过 0xcf8 访问 PCI, 只有 Microvm 平台的 DXE 阶段用 ECAM. 支持 UEFI 时, 要么选用或定制 ECAM 平台, 要么补上 0xcf8. Windows 是否需要它未验证.
- 0xcf8 若要补上, 只是同一份配置空间的另一个解码入口, 不影响其余设计.

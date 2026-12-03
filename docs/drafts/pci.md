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

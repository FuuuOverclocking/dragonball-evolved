# 资源空间与分配账本 (草案)

> 状态: 草案. 拆分自原 `docs/drafts/crates.md`, 结论未经原型验证.

对应 `docs/scope.md` 0.2 的设计约束: 所有资源分配 (GPA, PIO, GSI, BDF 等) 作为数据记录, 快照恢复与迁移时重放而非重算. 实现位于 `crates/primitive`.

## 1. 强类型坐标与 ID

不同资源空间使用不同类型, 互不混用:

| 模块 | 类型 |
| :--- | :--- |
| `gpa.rs` | `Gpa`, `GpaRange` |
| `pio.rs` | `PioPort`, `PioRange` |
| `irq.rs` | `Gsi`, `MsiVector`, `MsiMessage` |
| `pci.rs` | `PciSegment`, `Bdf`, `BarIndex` |
| `id.rs` | `VcpuId`, `MemslotId`, `RegionId`, `BackingId`, `DeviceId`, `QueueIndex` |
| `pow2.rs` | `Pow2` |

全部为本地类型, 直接 `#[derive(Serialize, Deserialize)]`.

## 2. 账本

`ledger.rs`: `RangeLedger`, `IdLedger`, 不可变, 操作 `allocate` / `reserve_exact` / `release` / `replay`.

## 3. 待验证性质

随机分配/释放/重放序列的性质测试, 证明 `RangeLedger::replay` 与 `IdLedger::replay`:

- 重放一致: 重放分配记录得到与原账本相同的状态.
- 无重叠: 任意时刻已分配区间互不重叠.
- 顺序无关: 对互不冲突的记录, 重放顺序不影响结果.

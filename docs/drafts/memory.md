# 动态内存: MemoryPlan 与 memslot/IOMMU 事务同步 (草案)

> 状态: 草案. 拆分自原 `docs/drafts/crates.md` (切面 4), 参考 Linux KVM ABI 与 QEMU, Cloud Hypervisor 源码, 结论未经原型验证.
>
> 对应 `docs/scope.md` 0.2: guest 内存布局运行时可增可减, 可能被 DMA 映射固定, 可能需要脏页跟踪.

## 1. 模块落点

```text
crates/memory/src/
├── plan.rs      # MemoryRegionSpec, MemoryPlan, MemoryTxPlan, diff, replay (纯数据)
├── backing.rs   # HostBacking (仅管 mmap/munmap, 零 VmFd)
└── view.rs      # GuestMemorySnapshot, GuestMemoryView
```

`memory` 分两层: 纯数据规划层, 与宿主映射层 (`rustix`, `vm-memory` 兼容). KVM memslot 与 IOMMU 同步留在 `vmm::machine` 外壳. `HostBacking::Drop` 只做 `munmap`, 绝不把 `VmFd` 塞进 `Drop`.

## 2. 规划层与宿主映射层

数据流: `MemoryPlan::diff(old, new) -> MemoryTxPlan -> vmm::machine::apply_memory_plan`

```rust
// crates/memory (pure planning layer)
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryRegionSpec {
    pub slot: MemslotId,
    pub range: GpaRange,
    pub access: MemoryAccess,
    pub dirty_log: bool,
    pub backing: BackingKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryTxPlan {
    /// Slots to delete first (removed, resized, backing-changed, or RO-flipped).
    pub deletes: Vec<MemoryRegionSpec>,
    /// Existing slots changing only `dirty_log` (eligible for KVM_MR_FLAGS_ONLY).
    pub flag_updates: Vec<MemslotFlagUpdate>,
    /// Slots to create strictly after `deletes`.
    pub creates: Vec<MemoryRegionSpec>,
    /// True when any `creates` range overlaps any `deletes` range:
    /// shell MUST inhibit/pause vCPUs around delete+create to avoid transient GPA holes.
    pub requires_vcpu_inhibit: bool,
}

impl MemoryPlan {
    pub fn insert(&self, spec: MemoryRegionSpec) -> Result<Self, MemoryPlanError>;
    pub fn remove(&self, slot: MemslotId) -> Result<(Self, MemoryRegionSpec), MemoryPlanError>;
    pub fn set_dirty_log(&self, slot: MemslotId, enabled: bool) -> Result<Self, MemoryPlanError>;
    pub fn diff(old: &Self, new: &Self) -> MemoryTxPlan;
    pub fn replay(regions: impl IntoIterator<Item = MemoryRegionSpec>) -> Result<Self, MemoryPlanError>;
}

// crates/memory (host mapping layer, zero VmFd)
pub struct HostBacking { /* owns mmap ptr + len; Drop calls munmap only */ }
#[derive(Clone)]
pub struct GuestMemorySnapshot { /* immutable Arc<[MappedRegion]> for lockless worker DMA */ }
pub struct GuestMemoryView { /* atomic publish/load of GuestMemorySnapshot */ }
```

`MemoryTxPlan` 编码了 KVM memslot 变更的四分类 (删除, 仅改 flag, 创建, 重叠时抑制 vCPU).

## 3. 事务编排偏序

位于 `vmm::machine`, 满足局部故障隔离:

- **Add**: `mmap HostBacking` -> 发布新 `GuestMemorySnapshot` -> `KVM_MR_CREATE` -> 外部 DMA/IOMMU map -> 向 guest 暴露 (暴露前任一步失败均可逆序回滚, 不终止 guest).
- **Remove**: guest 下线确认 -> 外部 DMA/IOMMU unmap -> 拉取脏页 -> `KVM_MR_DELETE` -> 发布移除后的 `GuestMemorySnapshot` -> 待旧快照引用归零后安全 `munmap` 并释放账本记录.

## 4. 待验证性质

随机增删 / 翻转 `dirty_log` / 重叠替换序列测试, 证明:

- `MemoryPlan::diff` 产出的 `MemoryTxPlan` 逐步应用到模拟表后, 与全量 `MemoryPlan` 视图严格等价.
- 中间步骤绝无 GPA 重叠或非法原地 resize.

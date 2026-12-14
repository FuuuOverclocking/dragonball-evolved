# Q5 视图发布与回收: 结论

> 状态: 已定 (2026-12-06). D1-D6 全部定案; TLA+ (docs/specs/q5) 与 S3 (F9-F12) 已完成. 依据: `docs/drafts/memory-survey.md` Q5, `docs/drafts/memory-survey/crosvm.md`, `docs/drafts/memory-findings.md` F2/F3/F4/F6/F7/F8/F9-F12, `docs/specs/q5/README.md`. 2026-12-08 修正: 租约归零只能在宽限期结束之后观察 (§6, TLA+ SplitEarly/SplitOrdered).

## 0. 摘要

- **核心拆分**: Q5 不是单一问题, 而是三个独立子问题 — **P1 发布** (让访问者看到新布局)、**P2 生命周期** (防止 use-after-unmap, 守卫 I3)、**P3 屏障** (写者确认旧视图已无人使用后再推进丢页、撤销 DMA 或回复 guest, 守卫 I4 / I7).
- **关键洞见**: 方案 (d) (预留虚拟地址空间、映射与 VM 同寿) 能从构造上消除 P2, 但**不能消除 P3**; 在 `virtio-mem` unplug 等场景下, 无屏障仍会导致旧位图写入落入已打洞页、静默重新分配宿主内存.
- **业界共识与分歧**: QEMU、Cloud Hypervisor、Firecracker、crosvm 四大 VMM 在运行期 RAM 收缩上 4/4 不 `munmap` 虚拟地址; 但只有 QEMU 具备通用的回收与屏障结构, 其余三家要么回避 RAM 移除, 要么按场景临时打补丁 (导致组合缺口或挂起风险).
- **选定方案**: **采用 (c) + (d) 组合 — RAM 预留 VA 与 VM 同寿、仅靠 `PUNCH_HOLE` / `MADV_REMOVE` 回收, 短临界区视图发布与回收屏障用 QSBR 实现, 长寿命读者改持细粒度区域租约 (lease), 各外部投影以统一的可组合撤销协议汇合后再跨过提交点执行副作用.**
- **正确性分层**: 宿主安全 (R1、I3、I7, 与设备无关, 不依赖 guest 守约) 由统一的 retire 协议保证; guest 可见语义 (撤销从何时开始、违约访问看到什么) 由各设备协议声明 (2026-12-06 与用户确认).
- **可验证切分**: 撤销 (retire) 状态收敛写成无副作用纯函数, 生命周期约束用 Rust typestate + 零大小证明编码, 并发协议以 TLA+ (第 2 步) 做模型检查并在 `memlab` S3 (第 1 步) 量化验证.
- **决定**: D1-D6 已全部定案 (见 §9).

## 1. 问题拆分: P1 / P2 / P3 (+ 长寿命读者)

| 子问题 | 内容 | 失败后果 |
| :--- | :--- | :--- |
| P1 发布 | 布局或块位图变化后, 新视图如何让 vCPU、设备 Worker 及外部进程看到 | 设备看不到新插入的 RAM 或新映射 (功能错误) |
| P2 生命周期 | 宿主虚拟地址映射何时可以 `munmap` | use-after-unmap, 进程 SIGSEGV 或读到复用页 (内存安全, 对应 I3) |
| P3 屏障 | 写者何时能确认 "旧视图与旧投影均已无人使用", 从而安全推进下一步协议 (丢页、撤销 DMA、向 guest 确认下线) | 违反 I4 / I7: 在访问者仍持旧视图时回复 guest "已拔出", 或在 DMA / 页引用存活时丢页导致视图分裂 (F8 已证实内核不会拦截) |

### 为什么方案 (d) 消除了 P2 却消不掉 P3

即使按最大内存预留 VA 且运行期永不 `munmap` (消除 use-after-unmap), P3 依然存在. 以 `virtio-mem` unplug 为例:

1. 设备 Worker 读取旧视图中的已插入位图, 校验块 B 合法, 正准备向块 B 写入数据.
2. 此时控制面将块 B 从位图移除, 并直接调用 `fallocate(PUNCH_HOLE)` 或 `madvise(MADV_REMOVE)` 丢弃块 B 对应的物理页.
3. Worker 的写入落入块 B 的 VA; 依据 `docs/drafts/memory-findings.md` F6, 对已打洞的 `MAP_SHARED` `memfd` 再次写入会静默重新分配新的物理页.

这一竞态不会导致进程崩溃 (不是 P2 内存安全问题), 但破坏了语义与资源核算: 已经向 guest 确认拔出的块重新占用了宿主机内存, 且可由恶意或有缺陷的 guest 主动触发. 因此, 要严格满足 I4 与 I7, 写者必须等待一个可观察的 P3 屏障, 确认所有依据旧视图做过检查的访问者都已退出临界区.

### 为什么长寿命读者不能放进短临界区

并非所有对 guest 内存的引用都是微秒级瞬时操作. 以下三类属于**长寿命读者**:

- **virtqueue 环缓存**: 队列在设备运行期间持续持有描述符表、avail/used ring 的映射引用.
- **在途异步 I/O** (`io_uring` / 阻塞磁盘与网络 I/O): 缓冲区指针交给内核后, 直到内核返回 CQE 才安全释放, 即使上层 future 被取消也不能提前解除映射 (见 `crosvm/cros_async/src/sys/linux/uring_executor.rs:302-326,410-416`).
- **IOMMU 导出区域 / DMA 长期固定**: 外部设备或软件 IOMMU 客户端在 guest 显式 `UNMAP` 前可能无限期持有映射.

如果把长寿命读者放进全局宽限期的读临界区, 一笔慢磁盘 I/O 或一个卡住的后端就会把整个 VM 的所有内存回收无限期卡死, 破坏有界等待与局部故障隔离. 因此必须将 "瞬时视图查找 (短临界区)" 与 "长寿命映射占用 (显式引用计数 / 租约)" 物理切分.

## 2. 关键事实 (内核与实测)

以下事实均来自 `docs/drafts/memory-survey.md` Q5 与 `docs/drafts/memory-findings.md`, 构成协议设计的硬边界:

1. **KVM memslot 删除自带 SRCU 同步**: KVM 对 `DELETE` / `MOVE` 执行两阶段更新 (Phase 1 设 `KVM_MEMSLOT_INVALID` + `synchronize_srcu_expedited` + 清 SPTE 刷 TLB; Phase 2 装入空/新槽 + 二次 SRCU 同步), 并等待 `mmu_notifier` 活跃计数归零 (`linux/virt/kvm/kvm_main.c:1636-1651,1824-1897`). x86 vCPU 在进入 guest 前释放 `kvm->srcu` 读锁、退出后重获 (`linux/arch/x86/kvm/x86.c:8355,8554`). 因此 `delete_memslot` 同步 ioctl 返回即代表 KVM 投影撤销完成.
2. **KVM 无原地换后备原语, 删建过渡期对活跃 guest 必然可见**: 对已有 slot 改 `userspace_addr` 返回 `EINVAL`, 异 slot 重叠同一 GPA 返回 `EEXIST` (F2). 在无 vCPU 抑制时, 活跃读循环中的 guest 在 600/600 轮 `delete_memslot + set_memslot` 替换中全部落入过渡期空洞并产生 `MmioRead` (每轮 1~4 次, F3); 此外 x86 指令模拟路径遇 `KVM_MEMSLOT_INVALID` 亦退化为 `KVM_EXIT_MMIO` (`linux/arch/x86/kvm/x86.c:5146-5188`).
3. **`PUNCH_HOLE` 与 `MADV_REMOVE` 等价且可重填充; `MADV_DONTNEED` 对 shared memfd 无效**: 在已映射且挂入 KVM memslot 的 sealed `memfd` (`F_SEAL_SHRINK`, `F_SEAL_GROW`, `F_SEAL_SEAL`, `MAP_SHARED`) 上, `fallocate(PUNCH_HOLE, KEEP_SIZE)` 与 `madvise(MADV_REMOVE)` 均立即释放宿主页、使 guest EPT 与宿主映射同步读到零且不影响相邻页, 之后重新写入可正常重新分配 (F6); 而 `madvise(MADV_DONTNEED)` 既不释放内存也不清零内容 (F7).
4. **内核不拦截对持有页引用 / 固定页的打洞**: 经 `vmsplice` 持有页引用后再 `punch_hole`, 页缓存立即释放、guest 看到新零页, 而页引用持有者仍读出旧页内容, 发生静默视图分裂 (F8). 因此 I7 ("被 DMA 固定的页面不会被丢弃或回收") 无法依赖内核兜底, 必须由 VMM 协议层保证.
5. **关闭 `KVM_X86_QUIRK_SLOT_ZAP_ALL` 消除无关 slot 全量重缺页**: 默认开启该 quirk 时, 删除无关的 2 MiB slot 耗时约 1.78~1.79 ms 且令 256 MiB 扫描区重扫耗时从约 0.8~1.0 ms 暴涨至 85.6~93.5 ms; 关闭后删槽降至约 20.4~21.2 us, 重扫保持 0.56~0.75 ms (F4).
6. **四大 VMM 运行期均不 `munmap` RAM 的 VA**: QEMU (`RAM_RESIZEABLE` / `virtio-mem`)、Cloud Hypervisor、Firecracker、crosvm 在 RAM 收缩上 4/4 避免运行期 `munmap` (`docs/drafts/memory-survey.md` Q5 "对我们的含义").

## 3. 方案评估

| 维度 | (a) quiesce (整机停顿) | (b) `Arc` + 原子替换 | (c) QEMU 式 RCU + 引用计数 | (d) VA 与 VM 同寿 |
| :--- | :--- | :--- | :--- | :--- |
| P1 发布 | 停机窗口内直接改 | `ArcSwap::store` | `rcu_set` + listener 同步更新 | 视图不变, 只改位图 |
| P2 生命周期 | 停机即安全 | 最后一个 `Arc` drop 时 `munmap` | 宽限期 + `owner` 引用归零 | 从构造上消除 (无运行期 `munmap`) |
| P3 屏障 | 有 (停机本身就是全局屏障) | 无 (`vm-memory` `GuestMemoryAtomic` 不等旧读者; 裸 HVA 脱离 `Arc` 保护) | 有 (`synchronize_rcu` / `call_rcu` 宽限期) | 无, 必须另加 |
| 读者热路径开销 | 零开销 | 每次快照需原子操作 (`arc-swap` 靠 debt 槽缓解) | 进出读临界区; 采用 QSBR 时可接近零开销 | 零开销 (位图检查除外) |
| 长寿命读者处理 | 必须先排空全部在途 I/O, 否则停不下来 | 持有 `Arc` 即可 | 必须改持引用计数, 不得跨阻塞 I/O 持读锁 | 不涉及 P2, 但 P3 仍需追踪 |
| 写者延迟 | 停全部 vCPU 与 Worker; 遇阻塞 I/O 时无上界 | 立即返回 | 一个宽限期 (若异步通知则不阻塞控制面) | 立即返回 |
| 回收发生的线程 | 写者线程 | 随机落到最后一个释放 `Arc` 的读者线程 (需转交回收线程防抖动) | 回收线程 / 控制面 | 不回收 VA (原地打洞) |
| 形式化难度 | 最低 (全局互斥) | 中: 引用计数易建模, 但缺屏障, 协议顺序须额外证明 | 中: 宽限期是 TLA+ 经典模型, 状态边界清晰 | P2 最低, 但 P3 缺口须单独补模 |
| 通用性 | 可覆盖所有操作, 代价过高 | 仅解决 P1 与 P2 | 完整覆盖 P1、P2、P3 | 仅覆盖 "RAM 不真正移除" 情形 |

### 评估结论

- **只有 (a) 与 (c) 能提供 P3 屏障**.
- **(a) 不适合作为通用内存回收机制**: 每次热拔或块回收都要停全部 vCPU 与设备 Worker, 且遇到慢/阻塞 I/O 时停顿时间无上界, 直接违背 `AGENTS.md` "局部故障就地隔离" 约束 (仅适用于 `Pause`、快照提交点等整机互斥操作).
- **(b) 本质是缺少等待屏障的 RCU**: `Arc` 引用计数归零虽然定义了对象寿命, 但写者无法等待旧快照排空 (`arc-swap-1.9.3/src/debt/mod.rs:81-114`, `vm-memory-0.18.0/src/atomic.rs:145-147` 显式不阻塞写者, 且裸 HVA 逃生口不受 `Arc` 约束), 因而无法单独守卫 I4 / I7.
- **(c) 是唯一在架构上同时满足 P1、P2、P3 的方案**; 将其与 (d) 组合, 可兼得 (d) 的零运行期 RAM `munmap` 简单性与 (c) 的完整 P3 屏障.

## 4. 业界做法归类

| 实现 | RAM 方案 | 设备内存回收 (BAR / pmem / blob) | P3 屏障 | 主要教训 |
| :--- | :--- | :--- | :--- | :--- |
| QEMU | (c) + 部分 (d) (`RAM_RESIZEABLE` / `virtio-mem` 预留 `max_length` VA, `qemu/system/physmem.c:2018-2070`, `qemu/hw/virtio/virtio-mem.c:473-484`) | `FlatView` + `call_rcu` 延迟 `munmap`, 重叠删建 slot 触发 `accel_ioctl_inhibit` (`qemu/accel/kvm/kvm-all.c:1904-1973`) | RCU 宽限期 + `mr->owner` 引用 + `MemoryListener` 发布前同步通知 (`qemu/system/memory.c:293-321,1085-1175`) | **可借鉴**: 短临界区宽限期与长寿命 owner 引用分离, listener 同步投影撤销. **不必照搬**: 全进程 urcu、BQL、`FlatView` 展平 |
| Cloud Hypervisor | (b) (`GuestMemoryAtomic` / `ArcSwap`), 生产代码从不调用 `remove_region`, RAM 永不 `munmap` (`cloud-hypervisor/vm-allocator/src/guest_memory.rs:454-518`) | 独立于 `GuestMemory`, PCI 热拔停机后 `Drop` 先删 memslot 再 `munmap` (`cloud-hypervisor/vmm/src/device_manager.rs:5577-5839`) | 仅增发布同步通知回调, 无回收排空屏障; `virtio-mem` unplug 先 discard 后 DMA unmap 无回滚 | 仅靠 `ArcSwap` 无法支撑真正移除与严格 I7 顺序 |
| Firecracker | (d) (启动/恢复一次性注册, 运行期只读零 `munmap`, 原位 `madvise` / `MAP_FIXED`, `firecracker/src/vmm/src/vstate/memory.rs:305-317,762-861`) | 独立于 `GuestMemoryMmap`, 热拔先删 KVM slot (借 KVM SRCU) 再 `munmap` (`firecracker/src/vmm/src/devices/virtio/pmem/device.rs:286-290`, `firecracker/src/vmm/src/vfio.rs:1255-1279`) | 无通用屏障; 用 `mprotect(PROT_NONE)` 拦未插块且硬禁止 VFIO 与 balloon/`virtio-mem`/pmem 共存 | 靠硬互斥与 `PROT_NONE` SIGSEGV 回避 P3 会损害局部故障隔离并限制功能组合 |
| crosvm | 静态 (d) (`GuestMemory` 不可变 `Arc<[MemoryRegion]>`, 无 RAM 热插拔与 `virtio-mem`, 原位 `MADV_REMOVE` / `PUNCH_HOLE`, `crosvm/vm_memory/src/guest_memory.rs:288-292`, `crosvm/vm_memory/src/guest_memory/sys/linux.rs:48-70`) | 独立于 `GuestMemory`, 主进程 `KvmVm::mem_regions` 独占 `Box<dyn MappedRegion>`, 经 `Tube` 同步先删 slot 再 `munmap` 或 `MAP_FIXED` 匿名只读覆盖 (`crosvm/hypervisor/src/kvm/mod.rs:322-332,857-879`, `crosvm/base/src/sys/linux/mmap.rs:789-791`) | 四套局部特化屏障: `vmm-swap` 走 (a) 停机 (`VcpuSuspendGuard` + `SIGSTOP`, `crosvm/swap/src/processes.rs:45-74`); CoIOMMU <-> balloon 同步 `UnpinRequest` (`crosvm/devices/src/pci/coiommu.rs:487-536`); 软件 `virtio-iommu` export 双向 eventfd (`crosvm/devices/src/virtio/iommu.rs:625-635`, 当前无调用方); 跨进程 `Tube` / `SHMEM_UNMAP + REPLY_ACK` | **教训**: 分散四套屏障留下组合缺口 (`NoIommu` VFIO + balloon 未互斥、`VfioDmabufUnmap` 未调 `vfio_dma_unmap`), 且等待慢/崩溃客户端的 eventfd 会永久挂起队列. **值得借鉴**: `UringReactor` 取消期保活 `_mem` 至 CQE (`crosvm/cros_async/src/sys/linux/uring_executor.rs:410-416`)、`MAP_FIXED` 匿名覆盖、用 `Box<dyn MappedRegion>` 所有权与字段析构序编码 P2 |

## 5. 选定方案: (c) + (d), 宽限期用 QSBR

结合调研与实测, 采用 **(c) + (d)** 组合方案:

1. **RAM 采用 (d) (预留 VA 与 VM 同寿)**:
   - 按最大内存容量预留连续 `PROT_NONE` 虚拟地址区间, 后备使用 sealed `memfd` + `MAP_SHARED | MAP_FIXED` (与 M0 决定及 H1 一致).
   - RAM 收缩与块回收只做 `fallocate(PUNCH_HOLE, KEEP_SIZE)` 或 `madvise(MADV_REMOVE)` 原地打洞, **严禁对 `MAP_SHARED` `memfd` 使用 `MADV_DONTNEED`** (依据 F7).
   - 新增 RAM (如热插区域) 仅涉及 P1 发布, 无需回收旧 RAM 映射.
   - 真正离开的设备映射 (`virtio-pmem`、VFIO BAR mmap) 走完整撤销路径: 全部投影撤销 + 宽限期 + 租约归零后再 `munmap` (全部 RAM 包括热拔 DIMM 均不运行期 `munmap`, 见 D6).

2. **不可变视图原子发布**:
   - 视图对象为不可变快照, 同时包含**区域放置表**与 **`virtio-mem` 已插入块位图** (位图同样属于发布内容, 使读者在单次快照内看到的区域与有效块集自洽).
   - `vmm-main` 单线程独占写权 (契合 `docs/drafts/threading.md` 原则), 发布新视图只需一次原子指针替换, 读者无锁读取.

3. **短临界区宽限期用 QSBR (Quiescent-State Based Reclamation)**:
   - **参与者**: 全部 vCPU 线程与本进程设备 Worker 线程 (显式注册, 数量小且固定/低频变动).
   - **静止点**: vCPU 线程每次进入 `KVM_RUN` 之前 (退出慢路径处理之后); 设备 Worker 线程每轮事件循环迭代之间.
   - **离线状态 (offline)**: vCPU 处于 `KVM_RUN` 期间、设备 Worker 阻塞等待 `epoll` / `io_uring` 事件期间标记为离线, 不参与也不拖延宽限期 (与 KVM 在进入 guest 前释放 `kvm->srcu`、以及 `urcu-qsbr` 的 `rcu_thread_offline` 机制一致). 线程回到在线态时自动重新加载最新视图版本.
   - **热路径开销**: 读者在两个静止点之间零锁、零原子引用计数操作, 仅在静止点写一次本线程纪元 (epoch) 计数.
   - **写者异步等待**: 控制面 (`vmm-main`) 发起宽限期后注册异步完成通知, **不提供阻塞式 `synchronize`**, 绝不阻塞单线程事件循环处理其他请求或 `Shutdown`.

4. **长寿命读者改持细粒度租约 (Lease)**:
   - 租约的引用计数加在**单个区域或块**上, 而不是整张视图, 避免一个设备的长 I/O 拖住无关区域的回收.
   - 在途 `io_uring` / 异步磁盘与网络 I/O (取消时须参照 crosvm `UringReactor` 保留租约直到内核返回 CQE)、virtqueue ring 缓存、以及未来的软件 IOMMU 导出均须在短临界区内获取对应区域的租约后再退出临界区.
   - **硬规则**: 任何读者不得跨阻塞操作或跨异步 `.await` 持有 QSBR 读临界区.

5. **投影撤销屏障可组合**:
   将所有派生视图统一建模为投影, 每类投影独立提供撤销操作与明确的完成信号, 写者只需收集全部完成信号即可闭合 P3 屏障:

| 投影 | 撤销操作 | 完成信号 |
| :--- | :--- | :--- |
| KVM | 删 memslot (`delete_memslot`) | 同步 ioctl 返回 (内核 SRCU 同步完成) |
| VFIO / IOMMUFD | `UNMAP_DMA` | 同步返回 |
| vhost-user | `REM_MEM_REG` | 后端 `REPLY_ACK` 回复 |
| 本进程 Worker / vCPU 慢路径 | 发布不含该范围的新视图 | QSBR 宽限期结束 |
| 长寿命读者 | 停止新租约分配 (新视图不可见) | 目标区域/块的租约计数归零 |

6. **为什么不用 `crossbeam-epoch`**:
   `crossbeam-epoch` 是面向内存释放 (P2) 的惰性回收器, 垃圾袋满或后续操作顺带推进才触发析构, 不提供写者可等待的 "全部旧读者已离开旧纪元" 完成屏障, 无法满足 P3 协议顺序要求.

7. **宿主安全与 guest 可见语义分层**:

   **(i) 何时真正需要替换 guest 可访问区间的后备**:

| 操作 | 是否替换后备 | 说明 |
| :--- | :--- | :--- |
| `virtio-mem` 插拔、`virtio-balloon` | 否 | 在原 memslot 与映射上原地打洞 (F6), 不替换后备 |
| ACPI DIMM 热插、`virtio-mem` 动态 slot 启用 | 否 | 仅新增 memslot, 不触碰已有区间 |
| DIMM 热拔、`virtio-mem` 整 slot 停用 | 否 | 删除 memslot 发生在 guest 确认之后 (`_EJ0`, 或 `VIRTIO_MEM_F_UNPLUGGED_INACCESSIBLE` 下全部块已拔出), guest 按协议不再访问 |
| VFIO BAR 重定位 | 否 (移动 GPA) | 后备不变, 仅搬移 GPA; 由 guest 写 BAR 触发 (驱动通常先关 Memory Space Enable), 过渡期访问落到 MMIO 退出 (读全 1、写丢弃) 本身符合 PCIe 未解码语义 (Q2 已定) |
| 切换 `KVM_MEM_READONLY` | 需要先删再建 | 典型来源为 pflash romd 模式切换, 已随 Q2 排除 |
| 设备共享内存窗口 (`virtiofs` DAX、`virtio-gpu` blob、`vhost-user` `SHMEM_MAP`) | **是** | BAR 窗口持续解码, 驱动按需将不同文件或 dmabuf 映射/撤销于窗口子区间; 以上均不在基线范围内 |

   **(ii) 两层职责边界**:
   - **宿主安全层** (与设备无关, 即使 guest 违约也必须成立): 保证 R1 / I3 / I7、进程内旧读者不得读到另一文件的内容、guest 违约访问只影响本 VM 且不得将 vCPU 推入不可恢复的错误路径. 该层由内存子系统的统一 retire 协议全权兜底.
   - **guest 可见语义层** (由各设备协议给出): 包括 **承诺点** (撤销从何时开始: BAR 写入、`_EJ0`、`virtio-mem` unplug 请求、DAX/blob unmap 请求; 后端崩溃等意外移除时无承诺点, 由宿主单方面发起) 与 **违约语义** (guest 在撤销期间或之后仍访问时应看到什么).

   **(iii) 违约语义到 KVM 投影撤销机制的映射**:

| 违约语义 | KVM 投影撤销机制 | 例子 | 状态 |
| :--- | :--- | :--- | :--- |
| `Trap` | 删除 memslot, 违约访问落到 MMIO exit, 由设备模型给出语义 (如读全 1、写丢弃) | PCI 未解码访问 (BAR 重定位)、DIMM / `virtio-mem` slot 停用 | **基线采用** |
| `ReadZero` | 保留 memslot, 用 `MAP_FIXED` 覆盖子区间 | 需要窗口持续可读的设备共享内存 (推断, 以各协议规范为准) | **推迟**; 进入范围前须先解决三项问题: (1) 只读匿名覆盖下 guest 写访问令 `KVM_RUN` 返 `-EFAULT` (`linux/arch/x86/kvm/mmu/mmu.c:3640-3641`), (2) VMA 切分膨胀撞上 `max_map_count` (见 `docs/drafts/memory-survey.md` 已知缺陷中的 Firecracker 条目), (3) 其他投影 (VFIO) 与进程内读者仍须走完整 retire 流程 |
| `Atomic` | 替换窗口内短暂抑制 vCPU | 不允许出现任何中间态的原子替换 | 基线无需求 |

   F3 的连续替换实验是构造出来的最坏情况, 用于确认 KVM 的过渡空洞行为, 不代表基线中会频繁发生此类替换.

## 6. 协议: 撤销 (retire) 的统一流程

无论撤销对象是 `virtio-mem` 块、热拔 `virtio-pmem`、VFIO BAR 还是未来可热拔区域, 均遵循同一五步状态机:

1. **发布移除**: 构造不含目标区域/块的新不可变视图并原子发布 (此后不再产生新的短临界区访问或新租约).
2. **并行撤销投影**: 向涉及该范围的所有外部投影 (KVM、VFIO/IOMMUFD、vhost-user) 派发撤销动作, 同时启动一轮 QSBR 宽限期.
3. **屏障汇合**: 异步等待投影确认与 QSBR 宽限期 (二者可并行); **目标租约归零只能在宽限期结束之后观察** — 宽限期结束之前, 持有旧快照的在线读者仍可合法获取新租约, 因此此前观测到的零计数不稳定. 三者均具备后才进入第 4 步.
4. **提交点 — 执行副作用**: 执行不可逆的宿主内存副作用 (RAM 块执行 `PUNCH_HOLE` / `MADV_REMOVE` 打洞; 离开的设备映射执行 `munmap`).
5. **协议应答**: 向 guest (如 `virtio-mem` 响应队列) 或控制面调用方回复完成.

**提交点定义**: 第 4 步之前尚未破坏后备内容或解除映射, 任何失败、超时或取消都可以无损回滚 (重新发布包含该区域/块的视图并恢复已撤销的投影); 一旦跨入第 4 步, 操作不可回滚.

### 由设备给出的两个参数

设备不自行实现屏障, 而是按 `docs/drafts/threading.md` 2.2 通过纯数据 Effect `RetireRequest { range, trigger, on_violation }` 向内存层提交请求:

- `trigger`: 撤销从哪个协议承诺点开始 (`BAR 写入`、`_EJ0`、`virtio-mem unplug`、DAX/blob `unmap`); 发生意外移除时由宿主单方面发起.
- `on_violation`: 违约访问语义 (`Trap` / `ReadZero` / `Atomic`).

内存层**仅依据 `on_violation` 选择 KVM 投影的撤销方式**, 其余所有步骤 (新视图发布、其他外部投影撤销、QSBR 宽限期、租约排空、提交点与回滚) 对所有设备完全一致.

```mermaid
stateDiagram-v2
    [*] --> Published
    Published --> Retiring : publish_without_range
    Retiring --> Published : rollback
    Retiring --> Quiesced : all_barriers_met
    Quiesced --> Discarded : discard_commit
    Discarded --> [*]
```

### 类型草图 (Typestate 与零大小证明)

以下为表达时序约束的 Rust 接口草图 (遵循 `AGENTS.md` 以 Typestate 和 ZST 编码不变量):

```rust
/// Zero-sized proofs produced only by the shell after each barrier completes.
pub struct ProjectionsRevoked(());
pub struct GracePeriodPassed(());
pub struct LeasesDrained(());

/// LeasesDrained can only be observed after the grace period: before it, online readers
/// holding a stale snapshot may still acquire new leases on the retiring range.
pub fn observe_leases_drained(
    grace: &GracePeriodPassed,
    counter: &LeaseCounter,
) -> Option<LeasesDrained> { ... }

pub struct Published;
pub struct Retiring;
pub struct Quiesced;

/// Range lifecycle encoded as a typestate; illegal transitions do not compile.
pub struct Region<S> {
    id: RegionId,
    _state: PhantomData<S>,
}

impl Region<Published> {
    /// Starts retirement after publishing a new view that excludes this region.
    pub fn begin_retire(self) -> Region<Retiring> { ... }
}

impl Region<Retiring> {
    /// Rolls back before the commit point (step 4) by re-publishing the region.
    pub fn rollback(self) -> Region<Published> { ... }

    /// Advances to `Quiesced` once all three P3 barrier proofs are present.
    ///
    /// Ordering constraint: `LeasesDrained` can only be minted via `observe_leases_drained`
    /// after `GracePeriodPassed` has already been obtained, whereas `ProjectionsRevoked` may
    /// complete in parallel with the grace period.
    pub fn finish_quiesce(
        self,
        _projections: ProjectionsRevoked,
        _grace: GracePeriodPassed,
        _leases: LeasesDrained,
    ) -> Region<Quiesced> { ... }
}

impl Region<Quiesced> {
    /// Commit point: consumes `Region<Quiesced>` by value to punch hole or unmap.
    pub fn discard(self, shell: &mut BackingShell) -> Result<(), DiscardError> { ... }
}
```

### 决策层与外壳层隔离

遵循 `AGENTS.md` "决策与副作用隔离" 原则:

- **纯决策层**: 撤销收敛逻辑写为纯函数 `fn step(state: RetireState, fact: Fact) -> (RetireState, Vec<Action>)`. 外部完成事件 (某投影确认、宽限期结束、租约归零、超时/取消) 作为不可变 `Fact` 输入, 返回下一状态与待执行 `Action` 列表 (`PublishView`, `RevokeProjection`, `StartGracePeriod`, `Rollback`, `CommitDiscard`, `ReplyGuest`). 不依赖时间、I/O 或锁, 便于单元测试、性质测试与直接对应 TLA+ 规约.
- **外壳层**: 负责实际原子发布视图、驱动 QSBR 纪元轮转与离线标记、维护租约原子计数、执行 KVM/VFIO/vhost-user ioctl 或 IPC 以及调用 `fallocate` / `munmap`, 并将结果转化为 `Fact` 喂回决策层.

## 7. 不变量与性质

本方案直接覆盖 `docs/drafts/memory-research.md` 的 I3、I4、I7, 并新增三条针对撤销协议的性质 R1-R3:

| 编号 | 性质描述 | 对应问题 | 验证手段 |
| :--- | :--- | :--- | :--- |
| **I3** | 无悬挂访问: 任何访问者 (vCPU、Worker、长寿命 I/O、外部设备) 都不会经由视图访问已 `munmap` 的宿主内存 | P2 | TLA+ 模型检查 (检查 `Discarded` 时无访问者持指针; TLC 已验证, 见 `docs/specs/q5`) + Rust 类型/生命周期 + `memlab` S3 实测 |
| **I4** | guest 可见顺序: guest 被告知存在的区域已就绪; 在 guest 收到拔出确认之前 (及之后), 撤销与应答满足协议偏序, 不会出现旧访问越过屏障 | P1, P3 | TLA+ 模型检查 (TLC 已验证, 见 `docs/specs/q5`) + 纯决策层单元测试 |
| **I7** | 固定约束: 被 DMA 固定 (VFIO / IOMMUFD / 长寿命租约) 的页面不会被丢弃或回收 | P3 | TLA+ 模型检查 (TLC 已验证, 见 `docs/specs/q5`) + 纯决策层性质测试 + S3 / 后续 VFIO 实测 |
| **R1** | 提交点之后不可见: 执行第 4 步打洞或 `munmap` 的瞬间, 任何投影、在线读者与活跃租约都不能再到达该范围 (消除 §1 中 "旧位图写穿已打洞页" 窗口) | P3 | TLA+ 模型检查 (核心安全不变量; TLC 已验证, 见 `docs/specs/q5`) + `memlab` S3 实测 |
| **R2** | 回滚安全: 在第 4 步提交点之前执行 `Retiring -> Published` 回滚, 对 guest 与设备观察者等价于从未发起撤销, 无数据丢失、无半吊子投影 | 事务一致性 | 纯决策层性质测试 (任意合法 `Fact` 交错前缀后回滚的状态等价性) + TLA+ 模型检查 (TLC 已验证, 见 `docs/specs/q5`) |
| **R3** | 活性 (Liveness): 在弱公平性假设下 (所有在线读者最终经过静止点或离线、所有租约最终释放、所有投影最终确认), 每次未取消的 retire 最终抵达 `Discarded` 并回复调用方 | 协议进度 | TLA+ 时序性质检查 (TLC 已验证, 见 `docs/specs/q5`) |

TLA+ 模型允许读者在任意时刻访问其快照内的块 (包括违约访问), 因此上述宿主安全性质不依赖 guest 守约. 屏障观察顺序 ("`LeasesDrained` 只能在 `GracePeriodPassed` 之后观察") 由 `SplitEarly` (反例) / `SplitOrdered` / `LivenessOrdered` 三个配置检查.

## 8. 与生命周期和故障隔离的关系

对照 `docs/lifecycle.md:95-135` 的四类运行期操作与 `docs/drafts/threading.md` 的单线程控制面模型:

- **操作分类归属**:
  - `virtio-mem` 块拔出与 `virtio-balloon` 充放属于 `docs/lifecycle.md` 3.3 **"等待 guest"** 类操作: 宿主发起目标变更后记录挂起意图即返回, 实际块级 retire 由 guest 发来队列请求触发.
  - DIMM、`virtio-pmem`、VFIO BAR 在宿主侧的映射撤销属于 `docs/lifecycle.md` 3.2 **"领域级变更"**: 在局部作用域内互斥, 保持 `Guest::Running`, 不把整机推入 `Guest::Busy`.
- **租约超时与 `Pause` 兼容**:
  - 当某个区域的租约因慢 I/O 或外部因素长期未归零时, 该 retire 停留在 `Retiring` 态挂起, **不阻塞 `vmm-main` 事件循环, 也不阻塞 `Pause` / 快照** (进入 `Paused` 时 `AllParked` 会先排空所有在途 I/O, 租约随之自然归零, 或直接回滚 `Retiring` 态保留清晰快照).
  - 达到策略超时后, 因尚未越过第 4 步提交点, 可执行干净回滚 (`Retiring -> Published`), 向 `virtio-mem` guest 回复 `VIRTIO_MEM_RESP_BUSY` (规范允许, 见 `docs/drafts/memory-research.md` Q7) 或向控制面返回领域错误, 满足 "局部故障就地隔离".
- **QSBR 宽限期卡住视为违约 Bug**:
  - 由于规则禁止跨阻塞操作持有 QSBR 临界区, 正常宽限期应在极短有界时间内完成. 若某参与线程长期既未进入离线态也未推进静止点纪元, 说明该线程违反了 "临界区有界" 不变量 (代码 bug 或死循环), 外壳必须通过看门狗检测并输出明确告警 (标明卡住的线程 ID), 而非静默永久挂起.
- **对比 crosvm `BasicMemoryMapper` 的教训**:
  - crosvm 的软件 `virtio-iommu` export 将不可信客户端的长期释放直接挂在 `request_queue` 的 `fault_resolved_event.await` 上 (`crosvm/devices/src/virtio/iommu.rs:625-632`), 单个客户端崩溃就会令整个 guest `virtio-iommu` 队列永久挂死或导致 worker 退出.
  - 我们的设计把 **"有界、受控的短临界区"** 放入 QSBR 宽限期, 把 **"可能长期不归还、需要超时与回滚的等待"** 隔离到细粒度租约与协议层 (`Retiring` 可回滚态), 从而把单设备/单区域故障严格限定在局部, 不拖垮全 VM.

## 9. 决定 (2026-12-06)

| 编号 | 问题 | 候选选项 | 决定与理由 |
| :--- | :--- | :--- | :--- |
| **D1** | 宽限期实现机制 | (1) 自实现轻量 QSBR (带在线/离线态); (2) 通用 epoch; (3) 仅用 `Arc` 不设宽限期 | **已定: (1) QSBR** (S3c 数据支持): vCPU 与 Worker 天生是事件循环, 静止点明确, 16 核实测读开销稳定在 `8.1 ns/iter` (快于 `arc_swap_load` 且较 `arc_clone` 快约 220 倍), 写者屏障 0.4~2.0 us, 实现几十行且极易用 TLA+ 建模; 仅用 `Arc` 要么无 P3 屏障要么多核缓存行争用崩塌 |
| **D2** | guest 可访问区间的后备替换策略 (依据 F3) | 各设备声明 `on_violation` (`Trap` / `ReadZero` / `Atomic`), 由内存层映射到 KVM 投影撤销机制 | **已定 (2026-12-06)**: 不做全局选择; 各设备声明 `on_violation`, 由内存层映射到具体机制; 基线只需要 `Trap`; `ReadZero` 推迟到 DAX、GPU blob、`SHMEM_MAP` 进入范围时再定 |
| **D3** | 写者等待 P3 屏障的方式 | (1) 异步通知 (挂起为 `Retiring` 状态, 事实到达后推进); (2) 同步阻塞等待 | **已定: (1) 异步通知**: 契合 `vmm-main` 单线程事件循环 (`docs/drafts/threading.md`), 不阻塞其他控制请求与 `Shutdown` |
| **D4** | 有 vIOMMU 映射指向待拔 `virtio-mem` 块时的策略 | (1) 拒绝拔出并向 guest 回复 `BUSY`; (2) 强制撤销该 IOVA 映射 | **已定: (1) 拒绝并回复 `BUSY`**: 强制撤销违反 guest 对 vIOMMU 映射的预期语义, 拒绝并保持 `Retiring -> Published` 回滚安全且堵住 QEMU VFIO+vIOMMU 悬空 pin 漏洞 |
| **D5** | 外部 `vhost-user` 后端的信任边界 | (1) 以 `REM_MEM_REG` + `REPLY_ACK` 回复为投影撤销完成依据 (后端违约仅影响本 VM); (2) 额外进程级隔离或强制断开重连 | **已定: (1)** 以 `REM_MEM_REG` + `REPLY_ACK` 回复作为投影撤销完成的依据; 后端违约只影响本 VM, 不危及宿主与其他 VM |
| **D6** | 是否允许运行期 `munmap` RAM (例如热拔 ACPI DIMM) | (1) 不允许: DIMM 同样在预留 VA 窗口内分配, 热拔仅删 memslot + 打洞; (2) 允许: 走完整 retire + `munmap` | **已定: (1) 不允许**: 与四大 VMM 实践一致, 让全部 RAM 在构造上满足 P2 (消除一切 RAM use-after-unmap), 仅把 `munmap` 留给独立设备映射 (VFIO BAR / pmem) |

## 10. 验证计划: TLA+ (第 2 步) 与 S3 (第 1 步)

### 第 2 步: TLA+ 并发协议规约与 TLC 模型检查

- **落点**: `docs/specs/q5/` (已完成: `Q5Retire.tla`、8 个 `.cfg`、`run.sh` 与 `README.md`).
- **状态变量**:
  - `ver` / `views`: 当前已发布视图版本 (自然数, 上界 `MaxVer = 4`) 与各版本的已插入块集合;
  - `rs` / `snap` / `checked`: 每个读者的在线/离线态、上次静止点加载的视图版本、以及短临界区内已校验待访问的块;
  - `lease`: 每个读者持有的长寿命租约目标块;
  - `proj`: 外部投影状态 (`mapped` / `revoked`);
  - `bs` / `gpTarget` / `data` / `acked` / `drainSeen`: 块状态 (`Published` / `Retiring` / `Discarded`)、宽限期目标版本、后备内容、guest 应答标志与外壳是否已签发 `LeasesDrained` 证明.
- **动作**:
  - 读者: 上线 (`GoOnline`)、下线 (`GoOffline`)、静止点 (`Quiescent`)、校验 (`Check`)、访存 (`Write`)、获取/释放租约 (`AcquireLease` / `ReleaseLease`);
  - 写者: 发起撤销并递增 `ver` (`BeginRetire`)、撤销投影 (`RevokeProj`)、采样租约并签发证明 (`ObserveDrained`)、提交点前主动回滚 (`Rollback`)、汇合屏障后打洞 (`CommitDiscard`)、应答 guest (`ReplyGuest`)、重插 (`Plug`).
- **检查规模**: 2 个读者 (`r1`, `r2`)、2 个块 (`b1`, `b2`)、1 个外部投影、`MaxVer = 4`.
- **工具环境**: 已基于 OpenJDK `21.0.13.1` 与 TLC `2.19` (`~/.local/lib/tla2tools.jar`) 完成全部 8 个配置的穷尽检查.

#### 结果

8 个配置的结果全部符合预期 (详表与反例轨迹见 `docs/specs/q5/README.md`):
- `NoBarrier.cfg` (1,179 不同状态, 00s): 6 步反例触发 `R1_NoReachAfterCommit` 违反, 复现了读者按旧快照 `Check` 后块被直接 `CommitDiscard` 的 TOCTOU 窗口.
- `QSBR.cfg` (19,734 不同状态, 01s): 仅短临界区读者时全部安全不变量无错通过.
- `QSBRWithLongLived.cfg` (2,315 不同状态, 00s): 7 步反例触发 `R1_NoReachAfterCommit` 违反 — 读者持租约后离线令 `GracePassed` 直接通过, 证实引入长寿命读者后单靠 QSBR 不够, 必须等待租约归零.
- `QSBRLease.cfg` (141,966 不同状态, 01s): QSBR + 租约 + 投影撤销 + 回滚下全部安全不变量无错通过.
- `Liveness.cfg` (67,892 不同状态, 13s, `MaxVer = 4`): 关闭回滚时 `R3_RetireCompletes` 与全部安全不变量均无错通过.
- `SplitEarly.cfg` (13,870 不同状态, 00s): 10 步反例触发 `R1_NoReachAfterCommit` 违反 — 宽限期结束前过早签发 `LeasesDrained` 证明 (`drainSeen = TRUE`), 随后旧快照读者获取新租约并下线, 越过提交点时租约仍存活.
- `SplitOrdered.cfg` (166,126 不同状态, 01s): 约束 `ObserveDrained` 仅在 `GracePassed` 之后执行, 全部安全不变量无错通过.
- `LivenessOrdered.cfg` (86,436 不同状态, 31s, `MaxVer = 4`): 分步有序观察下关闭回滚, `R3_RetireCompletes` 与全部安全不变量均无错通过.

### 第 1 步: `memlab` S3 试验

已在 `crates/vmm/src/memlab/qsbr.rs` 与 `crates/vmm/src/memlab/s3_reclaim.rs` 完成 QSBR 原型与 S3a-S3d 试验 (原型留在 `memlab`, 未进入正式 crate):

1. **复现并量化 "旧位图写入已丢弃块" 窗口 (S3a)**: 4 个短读者 Worker + 500 轮 unplug/打洞, 对比 `no_barrier` 与 `qsbr`.
2. **长寿命读者与租约 (S3b)**: 2 个短读者 + 1 个离线睡眠 100 us 写块的异步 I/O 线程 + 200 轮 unplug/打洞, 对比 `qsbr_only` 与 `qsbr_lease`.
3. **读者开销与写者延迟对比 (S3c)**: 1/4/16 Worker 下对比 `static`、`arc_swap_load`、`arc_clone`、`qsbr`.
4. **卡住读者边界 (S3d)**: 对比离线睡眠 200 ms vs 临界区内卡住 200 ms (50 ms 看门狗).

#### 结果

3 次 `--release` 独立运行全部通过并印证了 TLA+ 结论 (完整数据见 `docs/drafts/memory-findings.md` F9-F12):
- **S3a (F9)**: `no_barrier` 在 `delay_ns=2000` 下 3 次分别有 3/2/1 轮 (合计 6/1500) 发生打洞后静默重分配, `qsbr` 合计 0/3000.
- **S3b (F10)**: 存在离线长寿命 I/O 时 `qsbr_only` 600/600 轮 100% 重分配, 叠加租约 (`qsbr_lease`) 后 0/600.
- **S3c (F11)**: `qsbr` 在 1/4/16 核读开销稳定 `8.08~8.14 ns/iter` (写者屏障中位数 `0.4~2.0 us`), 快于无屏障的 `arc_swap_load` (`13.41~13.45 ns`), 而带屏障的 `arc_clone` 在 16 核退化至 `1766~1929 ns/iter`.
- **S3d (F12)**: 离线阻塞读者宽限期 `0.000 ms` 立即通过; 临界区内卡住的读者在 50 ms 看门狗处被准确检出 (`lagging=[0]`).

# Firecracker 内存设施调研

> 状态: M0 原始调研报告, 由研究子代理生成, 引用未全部人工核对.

## 概览
- 核心类型: `GuestMemoryMmap = vm_memory::GuestRegionCollection<GuestRegionMmapExt>` (`firecracker/src/vmm/src/vstate/memory.rs:38`), 基于 `vm-memory 0.18.0` (`firecracker/src/vmm/Cargo.toml:56-59`).
- 映射所有权: `KvmVm.common.guest_memory` (`firecracker/src/vmm/src/vstate/vm.rs:84`) 持有 `Arc<GuestRegionMmapExt>`, 内部 `GuestRegionMmap` 由 `_region: RawGuestRegionMmap` 独占 `munmap` 权, `vm_memory::GuestRegionMmap` 仅做非拥有代理 (`assert!(!mmap_region.owned())`, `firecracker/src/vmm/src/vstate/memory.rs:305-332,382`).
- 区域分类: `GuestRegionMmapExt` 区分 `GuestRegionType::{Dram, Hotpluggable}`, 记录 `slot_from`, `slot_size`, 以及每 slot 的 `plugged: Mutex<BitVec>` (`firecracker/src/vmm/src/vstate/memory.rs:96-101,399-411`).
- 独立设备内存: `virtio-pmem` 与 VFIO BAR 不进入 `GuestMemoryMmap`, 各自持有独立 `mmap` 与 KVM memslot (`firecracker/src/vmm/src/devices/virtio/pmem/device.rs:288-290`, `firecracker/src/vmm/src/vfio.rs:178,1154-1219`).
- 不可变布局流: 启动或恢复时在 `Arc::new(vm)` 前一次性分配 2 MiB 对齐虚拟地址 (匿名 / 快照文件 / 单一 sealed `MemfdBacking`) 并注册全部 `Dram` 与 `Hotpluggable` 区域 (`firecracker/src/vmm/src/builder.rs:217-239,572-576`); 设备激活时克隆 `GuestMemoryMmap` 存入 `ActiveState::mem`.
- 数据流: 一般路径走 `vm-memory` `Bytes`, 热路径走预解析 `GuestMemorySlice(Mut)` (virtqueue 环) 与 `IoVecBuffer(Mut)` (数据缓冲); 脏页合并用户态 `AtomicBitmap` (含队列延迟 `commit_dirty`) 与 KVM `get_dirty_log` 输出全量或稀疏差分快照.

## Q4 访问模型
- 做法:
  - **两层访问路径**:
    - 控制面与低频设备读写通过 `GuestRegionMmapExt` 实现的 `vm_memory::GuestMemoryRegion` + `GuestMemoryRegionBytes`, 调用 `Bytes::read_obj`/`write_obj`/`write_slice`, 内部走 `VolatileSlice` volatile 访问并自动标记 `Option<AtomicBitmap>`.
    - virtqueue 热路径在 `Queue::initialize` 中先按 VirtIO 规范校验对齐 (desc 16B / avail 2B / used 4B), 再预解析为 `desc_table: GuestMemorySlice`, `avail_ring: GuestMemorySlice`, `used_ring: GuestMemorySliceMut`, 每次访问跳过区域查找, 用 `ptr_at` 做长度边界检查后直接 `ptr.read_volatile`/`write_volatile`, 并在 `pop_unchecked` 与 `advance_used_ring_idx` 分别配 `fence(Ordering::Acquire)` 与 `fence(Ordering::Release)`.
    - 设备数据面 (`IoVecBuffer`/`IoVecBufferMut`, `SyncFileEngine`, `AsyncFileEngine`) 在构造描述符链时调用 `mem.get_slice(addr, len)` 校验整个范围位于单个区域内, 提取裸指针供 `readv`/`writev`/`io_uring` 或手工构造无位图 `VolatileSlice` 使用.
  - **越界与权限失败表达**:
    - 越界, 跨区域, 未对齐在解析阶段返回 `GuestMemoryError`/`QueueError`/`IoVecError`; `GuestMemorySlice::{read_obj, write_obj}` 越界返回 `Option::None`, 队列调用方将其视为不变量破坏直接 `.expect(...)` panic.
    - 未使用 `vm-memory 0.18` 的 `Permissions`/IOMMU 机制; 对 `virtio-mem` 未插槽位, 仅恢复路径的 `VmGenId`/`VmClock` 显式调用 `check_range_plugged`, 运行期 virtio 设备依赖宿主 `mprotect(PROT_NONE)` 硬件拦截 (用户态解引用触发 SIGSEGV 终止进程; 推断: `readv`/`io_uring` 传入 `PROT_NONE` 缓冲区时内核返回 `EFAULT`).
  - **用户态写入进入脏页记录的三条路径**:
    - 经 `vm-memory` `Bytes` 写入自动标记 `AtomicBitmap`.
    - `GuestMemorySliceMut::Tracked` (用于 used ring) 持有私有 `DirtyPages` (`AtomicU64`, 限 <= 64 页) 与一份 `GuestMemoryMmap`, 每次写仅对本地 `AtomicU64` 执行 `fetch_or(Release)` 以消除多线程共享位图争用; 在快照, 设备 `reset()`, `Vmm::drop` 及块设备 worker 退出时调用 `commit_dirty()` 刷回 `region.bitmap()`, 且 `Drop` 断言 `dirty.is_empty()` 防止遗漏.
    - I/O 读取到 guest 内存 (`IoVecBufferMut::readv_from`/`write_volatile_at`, `SyncFileEngine::read`, `AsyncFileEngine::pop`) **刻意绕开** `vm-memory` 的自动标脏, 使用无位图 `VolatileSlice` 或直接系统调用, 完成后按实际写入字节数手动调用 `mark_dirty_host` / `slice.bitmap().mark_dirty` / `mem.mark_dirty`. 原因是 `vm-memory` 的 `ReadVolatile` 在读失败时会把整个切片误标为脏, Firecracker 甚至通过 `clippy.toml` 的 `disallowed-methods` 在全仓禁用 4 个 `vm-memory` 读取方法.
  - **`GuestMemorySlice` 的生命周期取舍**:
    - `GuestMemorySlice` 不持有 `Arc` 或生命周期, 仅存 `(base: *mut u8, len: usize)`, 安全性完全依赖外部契约: 设备在 `ActiveState::mem` 持有 `GuestMemoryMmap` 直至 `reset`, 且 balloon 与 `virtio-mem` 回收页面时不 `munmap`. (注: 开启脏页跟踪时 `GuestMemorySliceMut::Tracked` 为支持 `commit_dirty` 实际仍克隆持有一份 `GuestMemoryMmap`).
- 证据:
  - `firecracker/src/vmm/src/vstate/memory.rs:889-926` (`GuestMemoryRegionBytes`, `GuestMemoryRegion`)
  - `firecracker/src/vmm/src/vstate/memory_slice.rs:30-108,111-296` (`GuestMemorySlice`, `GuestMemorySliceMut`, `DirtyPages`, `Drop` 断言)
  - `firecracker/src/vmm/src/devices/virtio/queue.rs:244-262,338-452,526-594` (对齐检查, 预解析, Acquire/Release fence, `commit_dirty`)
  - `firecracker/src/vmm/src/devices/virtio/iovec.rs:73-84,291-309,420-429,527-557` (`get_slice`, `mark_dirty_host`)
  - `firecracker/src/vmm/src/devices/virtio/block/virtio/io/sync_io.rs:108-144` (无位图 `VolatileSlice` 规避误标脏)
  - `firecracker/src/vmm/src/devices/virtio/block/virtio/io/async_io.rs:63-66,131-141,241-253` (io_uring CQE 完成时按实际字节数标脏)
  - `firecracker/src/vmm/clippy.toml:9-20` (禁用 `vm_memory::ReadVolatile` 等方法及原因说明)
  - `firecracker/src/vmm/src/devices/acpi/vmgenid.rs:117`, `firecracker/src/vmm/src/devices/acpi/vmclock.rs:116` (`check_range_plugged`)
  - `firecracker/docs/memory-hotplug.md:291-295,311-312` (访问未插槽位导致 SIGSEGV)
- 对我们的含义:
  - `vm-memory 0.18` 的 `ReadVolatile` 误标脏页缺陷说明不能盲信其自动标脏语义; 若采用 `vm-memory`, 必须在 I/O 外壳层按实际完成字节显式标脏并用 lint 守卫.
  - `GuestMemorySliceMut` 的 "写时记本地 `u64` + 边界 `commit_dirty` + `Drop` 守卫" 兼顾性能与可验证性 (Firecracker 已对 `DirtyPages` 写出 Kani 证明), 非常适合我们用 typestate/线性契约编码脏页提交义务.
  - 若要满足 "局部故障就地隔离" (不因恶意 guest 将描述符指向未插槽而导致 VMM 崩溃), 我们不能只依赖 Firecracker 式的 `mprotect(PROT_NONE)` fail-stop, 需在解析/访问层结合状态检查返回错误.

## Q5 视图发布与回收 (并发协议)
- 做法:
  - **Guest RAM (DRAM + `virtio-mem`) 采用方案 (d): VA 与 VM 同寿, 运行期绝不 `munmap`**:
    - `register_memory_region` 签名为 `&mut self`, 在启动/恢复构建 `Arc<KvmVm>` 之前一次性插入全部 DRAM 与 `virtio-mem` 区域, 运行期 `GuestMemoryMmap` 结构彻底只读不可变, 无需 `GuestMemoryAtomic`/RCU 发布新视图.
    - 全仓 `libc::munmap` 审计结果: 对 guest RAM 仅出现于 (1) 初始分配 2 MiB 对齐时的头尾裁剪 (`allocate_protected`), (2) `RawGuestRegionMmap::drop` (VM 销毁时, 且 `Vmm::drop` 先 `shutdown_vcpus` join 全部 vCPU 线程再释放设备与 VM). **运行期没有任何路径对 guest RAM 调用 `munmap`**.
    - 页面回收全部在原 VA 内原位完成: 匿名页用 `madvise(MADV_DONTNEED)`, 共享 memfd 用 `madvise(MADV_REMOVE)`, 私有的快照文件映射用 `mmap(MAP_FIXED | MAP_ANONYMOUS | MAP_PRIVATE | MAP_NORESERVE)` 原位替换 VMA (保留 VA, 若失败因旧映射已被破坏直接 `panic!`).
    - `virtio-mem` 拔槽通过 `mprotect(PROT_NONE)` 封锁访问但不 `munmap`, HVA 永不回收到宿主分配器.
  - **独立设备内存 (`virtio-pmem`, VFIO BAR) 在热拔时做运行期 `munmap`**:
    - 两者不进入 `GuestMemoryMmap`, 宿主 virtio worker 不持有其 HVA 引用, 唯一并发访问者是 KVM vCPU.
    - 回收协议依赖 KVM 内部 SRCU: `Pmem` 靠 Rust 结构体字段 drop 顺序强制先 `KvmMemSlot::drop` (`memory_size = 0`) 再 `PmemMmap::drop` (`munmap`); `VfioDevice` 拔出时先从 PCI 总线与 `mmio_bus` 移除并断言 `Arc::strong_count == 1`, `Drop` 中先删 KVM memslot 再 `munmap`.
  - **KVM 侧与 guest 可见顺序**:
    - `virtio-mem` 插槽顺序: 先 `mprotect(RW)` -> 再 `KVM_SET_USER_MEMORY_REGION` (失败回滚 `mprotect(PROT_NONE)`) -> 更新 `plugged` 位图 -> 更新 `VirtioMem::plugged_blocks` -> 向 guest 写 `ACK`.
    - `virtio-mem` 拔槽顺序: 先得 guest `UNPLUG` 请求 -> 先 `KVM_SET_USER_MEMORY_REGION(size=0)` -> 再 `mprotect(PROT_NONE)` (失败回滚加回 KVM 槽) -> 更新 `plugged` 与 `plugged_blocks` -> 最后 `discard_range` -> 向 guest 写 `ACK`.
    - 启动期强制在 `create_vcpus` (内部创建 irqchip) 之前注册全部初始 memslot, 避开 Linux 6.18+ `kvm_io_bus_register_dev` 触发的 SRCU 宽限期导致后续 memslot 更新等待数十毫秒.
- 证据:
  - `firecracker/src/vmm/src/vstate/memory.rs:229,237,305-317` (全部 guest RAM `munmap` 位置)
  - `firecracker/src/vmm/src/vstate/memory.rs:689-731,762-861` (`update_slot` 顺序与回滚, `discard_range`, `remap_anonymous_range` `MAP_FIXED` 与 `panic!`)
  - `firecracker/src/vmm/src/vstate/vm.rs:234-239,492-510` (Linux 6.18 SRCU 说明, `register_memory_region(&mut self)`)
  - `firecracker/src/vmm/src/builder.rs:217-250,572-584` (`Arc::new(vm)` 与 `create_vcpus` 前注册全部 memslot)
  - `firecracker/src/vmm/src/lib.rs:907-916` (`Vmm::drop` 先 join vCPU)
  - `firecracker/src/vmm/src/devices/virtio/mem/device.rs:514-573` (先 KVM 后提交位图再丢弃页)
  - `firecracker/src/vmm/src/devices/virtio/pmem/device.rs:159-170,260-271,286-290` (`Pmem` 字段 drop 顺序)
  - `firecracker/src/vmm/src/device_manager/pci_mngr.rs:487-513`, `firecracker/src/vmm/src/vfio.rs:1255-1279,1400-1406` (VFIO 拔出与 BAR `munmap`)
- 对我们的含义:
  - 对 RAM 采用方案 (d) 确实能把并发回收协议缩减到最小; 但如果未来支持运行期动态新增 RAM (如 ACPI DIMM 热插) 而非仅预留 `virtio-mem`, 则 `GuestMemory` 区域表将不再启动后冻结, 仍需针对新增区域考虑只增发布协议 (推断: append-only 或预留上限 VA 仍可避免 `munmap` 回收问题).
  - `pmem` 与 VFIO BAR 表明: 只要某个区域不进入通用 DMA `GuestMemory` 视图 (无宿主设备 worker 持有其 HVA), 仅凭 KVM 删槽的 SRCU 屏障即可安全 `munmap`.

## Q6 KVM memslot 策略
- 做法:
  - **混合粒度映射**:
    - `Dram`: 每区域 1 个 slot (`slot_size = region.len()`, `plugged = [true]`). x86_64 因 32-bit MMIO 洞 (3 GiB..4 GiB) 与 64-bit MMIO 洞 (256 GiB..512 GiB), DRAM 拆为 1-3 个区域.
    - `Hotpluggable` (`virtio-mem`): 单个区域均分为 `total_size / slot_size` 个连续 slot. 默认且最小 `slot_size = 128 MiB`, 默认且最小 `block_size = 2 MiB` (2 的幂), 强制校验 `slot_size` 整除 `total_size`, 为 `block_size` 整数倍, 且为 `64 * host_page_size` 的整数倍 (4 KiB 页为 256 KiB, 64 KiB 页为 4 MiB) 使每个 slot 在区域脏页位图中按 `u64` 字对齐 (`slot_words`).
    - 设备独立 slot: 每个 `virtio-pmem` 占 1 个 slot; 每个 VFIO 可 mmap BAR 拆段 (按 MSI-X 表或 `sparse_mmap_cap` 切分, 通常 <= 7 段) 各占 1 个 slot.
  - **上限与分配**:
    - 通过 `Kvm::max_nr_memslots()` 查询 `KVM_CAP_NR_MEMSLOTS`.
    - `VmCommon::next_kvm_slot: AtomicU32` 单调递增分配, **永不回收释放的 slot ID** (`pmem/device.rs` 中有显式 FIXME). 注意 `next_kvm_slot(slot_cnt)` 存在边界检查缺陷: 仅检查 `max_memslots <= next` 而非 `next + slot_cnt > max_memslots`.
  - **替换与移动**:
    - Guest RAM 无运行期替换; VFIO BAR 重定位直接对同一 slot 调用 `KVM_SET_USER_MEMORY_REGION` 修改 `guest_phys_addr` (利用 KVM move 能力, 不暂停 vCPU), 逐 BAR 移动并支持失败回移, 但因此不支持两 BAR 互换地址.
  - **脏页日志与大页对齐**:
    - `From<&GuestMemorySlot> for kvm_userspace_memory_region` 根据 `slice.bitmap().is_some()` 统一设置或清除 `KVM_MEM_LOG_DIRTY_PAGES`; 快照仅对已插 slot 调 `get_dirty_log` 并按 `slot_words` 字级 OR 合并.
    - `RawGuestRegionMmap::allocate_protected` 过分配并裁剪以保证所有 guest 区域 HVA 2 MiB 对齐 (`GUEST_MEMORY_ALIGNMENT`); `HugePageConfig::{Transparent, Hugetlbfs2M}` 强制总内存为 2 MiB 整数倍; `virtio-pmem` 强制 GPA/HVA 2 MiB 对齐, 文件尾部不足 2 MiB 部分先映匿名私有页再 `MAP_FIXED` 覆盖文件主体.
  - **Slot ID 恢复策略**:
    - **恢复时重算, 不记录**: `GuestMemoryRegionState` 不存 `slot_from`, `restore_memory_regions` 按区域顺序重新调 `next_kvm_slot(state.plugged.len())`; `Pmem` 恢复同样重新调 `next_kvm_slot(1)`.
- 证据:
  - `firecracker/src/vmm/src/vstate/memory.rs:42,127-248,406-439,534-564,618-623,1220-1231,1346-1367` (对齐, slot 拆分, flags, `slot_words`, 状态结构)
  - `firecracker/src/vmm/src/vmm_config/memory_hotplug.rs:59-102` (`block_size`, `slot_size`, `64 * page_size` 校验)
  - `firecracker/src/vmm/src/arch/x86_64/layout.rs:96-135`, `firecracker/src/vmm/src/arch/x86_64/mod.rs:119-153` (DRAM 分段)
  - `firecracker/src/vmm/src/vstate/kvm.rs:83-88`, `firecracker/src/vmm/src/vstate/vm.rs:85,215,448-458,513-577` (`max_nr_memslots`, `next_kvm_slot`, 注册与恢复重算)
  - `firecracker/src/vmm/src/devices/virtio/pmem/device.rs:141-156,199-251,300` (pmem 2 MiB 对齐, FIXME 不回收 slot)
  - `firecracker/src/vmm/src/vfio.rs:877-882,1043-1129,1222-1252,1365-1376`, `firecracker/docs/device-passthrough.md:288` (VFIO BAR 拆段与 move 限制)
  - `firecracker/src/vmm/src/vmm_config/machine_config.rs:63-75` (2 MiB 内存倍数约束)
- 对我们的含义:
  - `virtio-mem` 的 "块 (2 MiB) < KVM slot (128 MiB) < 区域" 三层结构在 memslot 上限与细粒度释放间取得极佳平衡, 且要求 `slot_size` 对齐 `64 * host_page_size` 使脏页合并免位移, 值得借鉴.
  - 必须使用可回收的 `IdLedger` 分配 KVM slot ID (避免 Firecracker 的泄漏 FIXME 与 `next_kvm_slot` 越界 bug); 且在构造时即可把 `slot_size` 约束编入纯决策校验.

## Q7 动态变化的种类与语义
- 做法:
  - **启动布局**:
    - 宿主在 `InstanceStart` 时一次性构建: DRAM 经 `arch_memory_regions` 分段; `virtio-mem` 从 `past_mmio64_memory` 按 128 MiB 对齐分配并初始化为全未插 (`mprotect(PROT_NONE)`); `pmem` 从 `past_mmio64_memory` 按 2 MiB 对齐分配; VFIO BAR 从 `mmio32_memory`/`mmio64_memory` 分配. 任一步失败即中止启动, 无运行期回滚问题.
  - **ACPI DIMM 热插**:
    - **不支持** (Firecracker 仅提供 `virtio-mem`, 未实现 ACPI 内存热插).
  - **`virtio-mem` 块插拔**:
    - 发起方: 宿主 `PATCH /hotplug/memory` 更新 `requested_size` (若大于 `usable_region_size` 则向上按 `slot_size` 扩大 `usable_region_size`, 仅 `UNPLUG_ALL` 可归零 `usable_region_size`) 并触发 config 中断; guest 异步发送 `PLUG`/`UNPLUG`/`UNPLUG_ALL`/`STATE` 请求. 激活时强制要求 guest 确认 `VIRTIO_MEM_F_UNPLUGGED_INACCESSIBLE`.
    - guest 永不响应: 明确可能, 无超时强拆, 需宿主轮询 `GET /hotplug/memory` 与 cgroup 限额兜底.
    - 改变视图: 块级改变物理页后备 (`discard_range`); 槽级按 `keep_plugged = slot_blocks.any(...)` 切换 KVM memslot 与 `mprotect(RW / PROT_NONE)`. 不改 `GuestMemoryMmap` 区域列表, 不通知 vhost-user.
    - 顺序与回滚: 按 slot 循环 `apply_range_to_slot`: 先 `update_slot` (KVM 与 `mprotect` 两步互为回滚, 回滚失败直接 `expect` panic), 成功后再更新 `plugged_blocks` 与 `plugged_size`, 拔出时最后 `discard_range` (丢弃失败仅记 metric 不回滚). 推断: 跨多 slot 请求若中途失败, 前序 slot 已提交不回滚, 仅返回 `Response::error()` 由 guest 靠 `STATE` 同步.
    - 与 VFIO 冲突: 静态与热插均硬禁止共存.
  - **Balloon 充放, free page hinting 与 free page reporting**:
    - 发起方: 传统充放由宿主 `PATCH /balloon` 写 `num_pages` + config 中断发起; hinting 由宿主 `/balloon/hinting/{start,stop}` 通过 `cmd_id` 发起; reporting 由 guest 定时主动发起.
    - guest 永不响应: 明确可能, 属 best-effort 协作.
    - 改变视图: **不改变** `GuestMemoryMmap` 或 KVM memslot. Inflate 先将最多 2048 个 PFN 排序去重合并为连续区间 (`compact_page_frame_numbers`), 与 hinting/reporting 均统一调 `mem.discard_range` 回收物理页; deflate 为空操作仅归还 used 描述符, 靠缺页回填零页.
    - 失败与回滚: `discard_range` 失败记日志/metric 并继续处理其余区间, 仍归还描述符; 唯 `File` 恢复下的 `MAP_FIXED` 失败直接 `panic!`.
    - 与 VFIO 冲突: 静态与热插均硬禁止共存.
  - **`virtio-pmem`**:
    - 发起方: 启动配置或运行期 PCIe 热插拔由宿主发起; 热拔通过 PCIe root port 优雅请求 guest 卸载 (guest 可能不响应) 或 `force` 强制拆除.
    - 改变视图: 独立分配/释放 `past_mmio64_memory` GPA, 独立 `mmap`/`munmap` 与独立 KVM memslot (只读时带 `KVM_MEM_READONLY`), 不进入 `GuestMemoryMmap`.
    - 顺序与回滚: 先 `mmap` 再加 KVM slot; 销毁先删 KVM slot 再 `munmap`. 与 VFIO 禁止共存.
  - **宿主后备 BAR (VFIO BAR) 映射, 解除与重定位**:
    - 发起方: 启动或 `PUT/DELETE /device-passthrough/{id}` 热插拔由宿主发起 (拔出支持优雅等待 guest 或 `force`); BAR 重定位由 guest 写 BAR / Command MSE 寄存器触发.
    - 改变视图: `mmio32`/`mmio64` 分配器, 独立 VFIO fd `mmap`, 独立 KVM memslot (按 MSI-X 表及 `sparse_mmap_cap` 拆段避开 MSI-X 页), 以及 `mmio_bus` 模拟范围. 不进入 `GuestMemoryMmap`, 不建立 P2P DMA 映射.
    - 顺序与回滚: 创建多段映射中途失败逐段删 KVM slot + `munmap`; BAR 重定位先 `ExactMatch` 预留新 GPA 再 `vfio_move_bar` 移 KVM slot 与 `mmio_bus`, 失败反向搬回 (反向搬回也失败则不释放新 GPA 防污染); 拔出先移出 PCI 总线与 `mmio_bus` 再 `Drop` 删 KVM slot 与 `munmap`.
- 证据:
  - `firecracker/docs/memory-hotplug.md:11-14,214-219,291-318,340-346` (无 ACPI 热插, guest 不配合, 保护与 vhost-user 限制)
  - `firecracker/src/vmm/src/devices/virtio/mem/device.rs:339-438,514-657,751-759` (`VirtioMem` 协议, `apply_range_to_slot`, `update_requested_size`, 强制 feature)
  - `firecracker/src/vmm/src/devices/virtio/balloon/device.rs:381-491,543-658,717-732,823-872`, `firecracker/src/vmm/src/devices/virtio/balloon/util.rs:10-62` (inflate/deflate/hinting/reporting, PFN 合并)
  - `firecracker/docs/ballooning.md:62-95,362-364,499-505` (协作模型与不响应)
  - `firecracker/src/vmm/src/devices/virtio/pmem/device.rs:86-295`, `firecracker/src/vmm/src/device_manager/mod.rs:580-587` (`Pmem` 热插拔与生命周期)
  - `firecracker/src/vmm/src/vfio.rs:415-467,857-1279`, `firecracker/src/vmm/src/device_manager/pci_mngr.rs:351-513`, `firecracker/docs/device-passthrough.md:105-120` (VFIO BAR 映射, 重定位与拔出)
  - `firecracker/src/vmm/src/resources.rs:301-350`, `firecracker/src/vmm/src/device_manager/mod.rs:147-154,532-537,641-647` (VFIO 互斥校验)
- 对我们的含义:
  - 所有需 guest 配合的操作 (`virtio-mem`, balloon, 优雅 PCIe 拔出) 在决策层必须建模为 "目标状态 vs 已确认状态" 的异步收敛, 不可假设有限步完成.
  - `virtio-mem` 逐 slot 提交的设计避免了大事务回滚复杂性, 但需在协议规约中明确半完成态下 `STATE` 查询与 KVM 视图的投影一致性 (I2).

## Q8 DMA 映射与固定
- 做法:
  - **无 vIOMMU, 仅 Legacy VFIO Type1 全量恒等映射**:
    - 仅支持 `/dev/vfio/vfio` + `KVM_DEV_TYPE_VFIO` 单一 `VfioContainer`, 显式不支持 `iommufd` 与 `virtio-iommu`.
    - 挂载首个 VFIO 设备时 (`self.vfio_devices.is_empty()`), `vfio_dma_map_guest_memory` 遍历 `guest_memory`, 仅对 `GuestRegionType::Dram` 以 `IOVA = GPA`, `size`, `hva = region.as_ptr()` 调用 `container.vfio_dma_map`, 一次性固定全部 DRAM 物理页 (要求 `RLIMIT_MEMLOCK >= guest_mem_size`).
    - 拔出最后一个 VFIO 设备时, 最后一个 VFIO group 从 container 分离, 由内核自动释放全部 DMA 映射与页面固定; 下次再挂载时重新映射.
    - 不对 BAR 建立 DMA 映射 (不支持 P2P DMA).
  - **与 balloon / virtio-mem / pmem 的共存**:
    - **完全禁止共存**: 启动期 `VmResources::validate` / `compatible_with_*` 与运行期 `DeviceManager::hotplug_device` / `hotplug_passthrough_device` 双向拒绝 VFIO 与 `Balloon`, `Mem` (`virtio-mem`), `Pmem` 的任何组合.
    - 因此 Firecracker 未实现类似 QEMU `RamDiscardManager` 的按块同步映射机制, 靠静态/动态互斥直接规避固定页被丢弃 (I7).
- 证据:
  - `firecracker/src/vmm/src/vfio.rs:1209-1210,1408-1451` (`vfio_dma_map_guest_memory`, `vfio_create_kvm_vfio_device_and_vfio_container`, 无 P2P)
  - `firecracker/src/vmm/src/device_manager/pci_mngr.rs:386-395` (首设备挂载时建映射)
  - `firecracker/src/vmm/src/resources.rs:301-350`, `firecracker/src/vmm/src/device_manager/mod.rs:147-154,532-537,641-647` (互斥检查)
  - `firecracker/docs/device-passthrough.md:36-45,118-120,267-273,284-285,295-298` (无 iommufd, 无 virtio-iommu, 与 balloon/virtio-mem/pmem 互斥, 全部 pin 住)
- 对我们的含义:
  - Firecracker 的 "互斥禁用" 对 MVP/早期里程碑是一种干净的防御手段 (可在纯决策层用不变量禁止 VFIO + balloon 组合), 但无法满足我们后续 "VFIO + `virtio-mem` 同步映射" 与 "VFIO + `virtio-iommu`" 的需求; 需参考 QEMU `RamDiscardManager` 补齐按块同步接口, 而不能照搬 Firecracker 的互斥裁剪.

## Q9 脏页跟踪
- 做法:
  - **两路来源按位并集**:
    - 位图结构为 `DirtyBitmap = Vec<Vec<u64>>` (每区域一张, 每宿主页 1 bit).
    - **来源 1 (用户态设备写入)**: `GuestRegionMmap` 内置 `Option<AtomicBitmap>`. 自动标脏 (`vm-memory` `Bytes`), 队列本地延迟标脏 (`GuestMemorySliceMut::commit_dirty`), 以及 I/O 外壳手工标脏 (`mark_dirty_host` / `slice.bitmap().mark_dirty` / `mem.mark_dirty`) 均汇入此位图.
    - **来源 2 (KVM vCPU 写入)**: `take_dirty_bitmap` 先原子 `get_and_reset` 取出并清空 `AtomicBitmap`, 再遍历每个 `plugged` slot 调用 `VmFd::get_dirty_log` (同时清空 KVM 侧日志), 经 `slot_words(i)` 按 `u64` 字 OR 合并入区域位图.
    - **未启用跟踪时的 Diff 回退**: `track_dirty_pages == false` 时, `SnapshotType::Diff` 退化为用 `mincore(2)` 过近似常驻页作为位图 (要求宿主无 swap).
  - **外部写者缺口处理**:
    - vhost-user, VFIO DMA 与 `SharedMemfd` 外部后端写入均不进入脏页跟踪. 对此 Firecracker 规定: 存在 vhost-user 或 VFIO 设备时 `can_snapshot` 直接拒绝快照; 曾热插过 vhost-user 或 VFIO 时置 `can_create_diff_snapshots = false`, 即使后续拔出也必须先做一次 Full 快照将其复位为 `true` 才允许 Diff; `SharedMemfd` 外部后端写入仅在文档警告会漏页.
  - **开关边界与完整性保证**:
    - **无运行期动态开关**: `track_dirty_pages` 在启动或恢复时静态固定且全局一致 (所有区域全开或全关, `tracks_dirty_pages` 断言), 彻底避开了动态开启/关闭边界的在途写入竞态.
    - **停机取脏顺序**: 强制 `Paused` (停 vCPU 与主事件循环) -> `save_state` 内调用 `prepare_save` 暂停并排空块设备多线程 worker / `io_uring` -> `device_manager.commit_dirty()` 刷出全部队列本地脏页 -> `take_dirty_bitmap()` -> 写文件并 `flush`/`sync_all`.
    - **失败保脏回滚**: 无论 `merge_slot_kvm_dirty_logs` 中途失败, 还是写文件/`flush`/`sync_all` 失败, 均调用 `store_dirty_bitmap` 将已取出的脏页写回 `AtomicBitmap`, 确保下一次快照不丢页.
    - **迁移冻结布局**: 因不支持活迁移 precopy, 无专门布局冻结机制, 靠 `Paused` 停止事件循环间接阻止 `virtio-mem` 变更.
- 证据:
  - `firecracker/src/vmm/src/lib.rs:292,470-521,817-819,836` (`DirtyBitmap`, `can_snapshot`, `can_create_diff_snapshots`)
  - `firecracker/src/vmm/src/vstate/memory.rs:1147-1155,1322-1376,3189-3215` (`take_dirty`, `merge_slot_kvm_dirty_logs`, `store_dirty_bitmap`, `set_bits` 及 Kani 证明)
  - `firecracker/src/vmm/src/vstate/vm.rs:619-663,722-753,870-901` (`take_dirty_bitmap`, `tracks_dirty_pages`, `resident_pages`, `mincore_bitmap`, `put_back` 失败回滚)
  - `firecracker/src/vmm/src/persist.rs:148-184` (`create_snapshot` 完整顺序与 `commit_dirty`)
  - `firecracker/src/vmm/src/device_manager/persist.rs:330-333`, `firecracker/src/vmm/src/devices/virtio/block/virtio/device.rs:793-809` (`prepare_save` 排空异步 worker)
  - `firecracker/docs/snapshotting/snapshot-support.md:210-216,334-344`, `firecracker/docs/snapshotting/shared-memfd.md:280-284`
- 对我们的含义:
  - "取脏后写盘失败必写回 `store_dirty_bitmap`" 是保证 I5 (不丢脏页) 在 I/O 故障下仍成立的关键设计, 我们应纳入快照与 precopy 轮次失败恢复协议.
  - "曾挂载未跟踪写者 (VFIO / vhost-user) -> 污染增量基线直至全量刷新" 的状态位 (`can_create_diff_snapshots`) 是极简且严格的状态机规则.
  - Firecracker 避开了动态开关脏页跟踪与运行期 precopy, 这两处正是我们需要自己用 TLA+ 补齐的并发协议 (尤其是与 `GuestMemorySliceMut` 本地脏页缓冲及 `virtio-mem` 布局冻结的交互).

## Q10 快照, 迁移与热升级
- 做法:
  - **持久化格式与内容**:
    - **状态文件**: `Snapshot<MicrovmState>` 采用 `bitcode` 序列化 + 64-bit 架构 magic + SemVer 版本头 + 尾部 8 字节 CRC64, 加载限制上限 10 MB 防 DoS.
    - **内存文件**: 所有区域按顺序无缝串联, 不含文件头; `dump` (全量) 跳过未插 `virtio-mem` slot 用 `seek` 留稀疏空洞; `dump_dirty` (差分) 将连续脏页合并为单次 `write_all_volatile`, 干净页与未插 slot 一律 `seek` 留空洞. 若 Diff 目标文件已存在且大小一致则不 truncate 而原地覆盖合并, 否则产出独立稀疏层供外部 `snapshot-editor` rebase.
    - **内存元数据 (纯数据)**: `GuestMemoryState` 保存每区域的 `(base_address, size, region_type, plugged: Vec<bool>)`; `VmState` 另存 `ResourceAllocatorState` (4 个地址分配器, 不存 GSI 分配器); `VirtioMemState` 保存 `addr`, `region_size`, `block_size`, `usable_region_size`, `requested_size`, `slot_size`, `plugged_blocks`; `PmemState` 保存 `config_space` (GPA/size) 与宿主机文件路径.
  - **跨进程 fd 移交 (`mem_backend.rs`: UFFD 与 `SharedMemfd`)**:
    - Firecracker 无内置活迁移/进程热升级, 但通过 `SharedMemfd` (Developer Preview) 为外部迁移工具提供跨进程内存移交原语: `MemfdBacking` 预创建并 `seal` (`SealShrink | SealGrow | SealSeal`) 单一 memfd, 其内部区域偏移布局与完整内存快照文件逐字节一致.
    - `Handshake::send` 经 UDS 单次 `sendmsg` 发送 JSON `Vec<GuestRegionMapping>` (`base_host_virt_addr`, `size`, `offset`, `page_size`) 附带 `SCM_RIGHTS` fds: `Uffd` 恢复传 `[uffd]`, `SharedMemfd` 恢复传 `[uffd, memfd]`, `SharedMemfd` 启动传 `[memfd]`. 发送后刻意 `std::mem::forget(socket)` 保持连接至进程退出, 避免对端先看到 EOF 且便于对端用 `SO_PEERCRED` 获取 PID 并感知退出.
  - **恢复顺序**:
    1. 读取并验证状态文件 (CRC + `snapshot_state_sanity_check`: 校验 DRAM 非空单槽, 至多 1 个 `Hotpluggable` 区域且经 `VirtioMemState::validate_layout` 校验块状态与槽状态严格匹配), 应用设备路径 override.
    2. 按 `MemBackendType` 建映射: `File` (`MAP_PRIVATE` 按需缺页, 禁 2M hugetlbfs); `Uffd` (匿名映射 + 注册 `UFFD_FEATURE_EVENT_REMOVE` + UDS 传 `[uffd]`); `SharedMemfd` (单一 `MemfdBacking` `MAP_SHARED` + 注册 UFFD + UDS 传 `[uffd, memfd]`).
    3. 创建 `KvmVm`, 调 `restore_memory_regions` 重算 slot ID, 注册已插 slot 到 KVM, 对未插 slot 执行 `mprotect(PROT_NONE)`, 保存 `uffd`.
    4. 先恢复 `pmem_devices` 注册其 KVM memslot, 再 `create_vcpus` (避开 Linux 6.18 SRCU 延迟).
    5. 恢复 vCPU 状态并同步 TSC offset -> `kvm_vm.restore_state` (恢复 irqchip/clock/`ResourceAllocator`) -> `DeviceManager::restore` (放在 KVM 状态后, 避免 VMGenID/VMClock 写入并注入的中断被 `set_irqchip` 覆盖).
    6. 启动 vCPU 线程进入 `Paused` 态, 按需 `resume_vm`. (VFIO 不支持快照, 无恢复 DMA 映射步骤).
  - **纯数据 vs 所有者分层**:
    - 纯数据 (`Serialize + Deserialize`): `MicrovmState`, `GuestMemoryState`, `ResourceAllocatorState`, `VirtioMemState`, `BalloonState`, `PmemState`, `GuestRegionMapping`.
    - 所有者 (RAII 资源句柄): `RawGuestRegionMmap`, `MemfdBacking`, `Uffd`, `KvmMemSlot`, `PmemMmap`, `VfioDevice`.
- 证据:
  - `firecracker/src/vmm/src/snapshot/mod.rs:11-22,49,68-232` (快照文件封装, bitcode, CRC64, 10 MB 上限)
  - `firecracker/src/vmm/src/vstate/memory.rs:445-501,1040-1117,1220-1249,1275-1318,1428-1456,1613-1650` (`dump`, `dump_dirty`, `MemfdBacking`, `GuestMemoryState`, `create_memfd`)
  - `firecracker/src/vmm/src/vstate/vm.rs:671-717` (原地合并 vs 覆盖)
  - `firecracker/src/vmm/src/persist.rs:311-371,398-506,599-687` (`snapshot_state_sanity_check`, `restore_from_snapshot`, `File`/`Uffd`/`SharedMemfd`, `register_uffd`)
  - `firecracker/src/vmm/src/mem_backend.rs:26-136` (`GuestRegionMapping`, `Handshake::send`, `forget(socket)`)
  - `firecracker/src/vmm/src/builder.rs:549-677` (`build_microvm_from_snapshot` 精确恢复序列)
  - `firecracker/src/vmm/src/devices/virtio/mem/persist.rs:24-95`, `firecracker/src/vmm/src/devices/virtio/pmem/persist.rs:20-25`, `firecracker/src/vmm/src/vstate/resources.rs:116-161`
  - `firecracker/docs/snapshotting/shared-memfd.md:19-50,173-204`, `firecracker/docs/snapshotting/handling-page-faults-on-snapshot-resume.md:124-146`
- 对我们的含义:
  - `MemfdBacking` "单一 sealed memfd 与快照文件同布局" 的设计可直接复用于我们的 fd handover 热升级: 旧进程移交 memfd + 纯数据内存图, 新进程无需拷页即可按记录原地重建映射与 KVM memslot.
  - 恢复期 `snapshot_state_sanity_check` + `VirtioMemState::validate_layout` 把反序列化后的跨组件不变量 (如 slot 位图 = 块位图的聚合投影) 集中在纯函数入口校验, 可防止损坏状态导致外壳层 panic 或未定义行为.

## 已知缺陷与痛点
- **`vm-memory` 读失败误标脏页**: `ReadVolatile::read_volatile` 等在读失败时将整段切片标脏, 会导致 UFFD 活跃期外部快照损坏; Firecracker 被迫用 Clippy 全仓封禁 4 个 trait 方法并手写无位图 `VolatileSlice` + 显式标脏 (`firecracker/src/vmm/clippy.toml:9-20`, `firecracker/src/vmm/src/devices/virtio/block/virtio/io/sync_io.rs:111-142`, `firecracker/src/vmm/src/devices/virtio/iovec.rs:538-550`).
- **`File` 后端快照恢复 + Balloon 引发 VMA 耗尽与进程崩溃**: `remap_anonymous_range` 用 `MAP_FIXED` 替每段离散丢弃页打匿名洞, 每段最多增 2 个 VMA; ~32K 非连续 4K 页 (~128 MiB) 即可撞穿默认 `vm.max_map_count=65530`, `MAP_FIXED` 失败后旧映射已撤销不可恢复只能 `panic!` (`firecracker/src/vmm/src/vstate/memory.rs:801-858`, `firecracker/docs/ballooning.md:520-530`). 且 TODO 记录 `remap_anonymous_range` 未重施 `madvise` 会丢失 THP 的 `MADV_HUGEPAGE` (`firecracker/src/vmm/src/vstate/memory.rs:811-813`).
- **`hugetlbfs` 与传统 Balloon 冲突及旧内核限制**: Linux 传统 balloon 每次最多充 1 MiB (< 2 MiB 巨页), 无法释放整页反而触发边缘 `write_bytes` 清零导致分配未触碰巨页, 推高宿主内存 (`firecracker/src/vmm/src/vstate/memory.rs:752-756,781-792`, `firecracker/docs/ballooning.md:114-132`); 且 < 5.18 内核拒绝匿名 hugetlbfs 上的 `MADV_DONTNEED` (`firecracker/docs/hugepages.md:101-105`).
- **`discard_range` 清零边缘未标脏**: `hugetlbfs` 边缘使用裸 `std::ptr::write_bytes` 写零却未更新 `AtomicBitmap`, 整个 `discard_range` 亦不标脏 (`firecracker/src/vmm/src/vstate/memory.rs:762-793`), 推断: 若在 `File` 恢复或差分快照链路中发生边缘清零, 下一次 Diff 快照不会包含该页零值.
- **Free page hinting 规范级竞态**: guest 可能在 VMM 收到 hint 前回收并重用页面导致数据损坏, 仅能靠 UFFD `WRITEPROTECT` 规避 (但 shmem/hugetlbfs 需内核 >= 5.19) (`firecracker/docs/ballooning.md:474-496`).
- **`virtio-mem` `mprotect(PROT_NONE)` 保护边界缺陷**: 恶意 guest 诱使设备访问未插槽位会令 Firecracker 进程 SIGSEGV 崩溃; 且该保护对 `vhost-user` 外部进程无效 (`firecracker/docs/memory-hotplug.md:291-295,311-312,340-346`).
- **KVM slot 分配器泄漏与越界检查 bug**: `next_kvm_slot` 永不回收已释放 slot (`firecracker/src/vmm/src/devices/virtio/pmem/device.rs:141-145` FIXME), 且 `next_kvm_slot(slot_cnt)` 仅判断 `max_memslots <= next` 未校验 `next + slot_cnt > max_memslots` (`firecracker/src/vmm/src/vstate/vm.rs:448-458`).
- **VFIO 功能互斥与 `Bus` 竞态**: VFIO 无法与 balloon / `virtio-mem` / `pmem` / 快照共存, BAR 逐个重定位无法交换地址 (`firecracker/docs/device-passthrough.md:255-263,281-298`); `vfio.rs` 注释记录 `Bus` 分发存在竞态可使无效 `base` 漏入处理函数 (`firecracker/src/vmm/src/vfio.rs:290-294`).
- **UFFD / `SharedMemfd` 外部依赖脆弱性与内核陷阱**: 外部处理进程崩溃导致 vCPU/VMM 永久挂死 (`firecracker/src/vmm/src/mem_backend.rs:99-125`, `firecracker/docs/snapshotting/shared-memfd.md:273-279`); Linux < 6.4 下 `SharedMemfd` + THP 会被 `khugepaged` 静默清零未填充页 (`firecracker/docs/snapshotting/shared-memfd.md:248-258`); `SharedMemfd` 启动后做 Full 快照会触碰并实体分配全部空洞页 (`firecracker/docs/snapshotting/shared-memfd.md:285-291`); `GuestRegionMapping::page_size_kib` 字段名错误但因 API 兼容被迫保留 (`firecracker/src/vmm/src/mem_backend.rs:37-41`).
- **脏页跟踪与大页 / `mincore` 痛点**: 开启脏页跟踪迫使 KVM 退化为 4K 页表抵消大页收益 (`firecracker/docs/hugepages.md:87-90`); 关闭跟踪走 `mincore` 在开 swap 时漏页, 因 AMD 5.10 核上 `mlock2`/`munlock` 引起 100%/30ms 快照性能退化而暂无法修 (`firecracker/src/vmm/src/vstate/vm.rs:871-875`).
- **次要泄漏与未决问题**: `PmemMmap::new` 非 2 MiB 对齐分支中第二次 `MAP_FIXED` 失败时泄漏首次 `mmap` (`firecracker/src/vmm/src/devices/virtio/pmem/device.rs:227-249`); `vhost-user` `reset()` 失败后外部后端仍可写已释放的 guest 内存 (`firecracker/src/vmm/src/devices/virtio/device.rs:254-269` TODO).

## 对假设 H1-H5 的证据
- **H1 (预留 VA, 映射与 VM 同寿, 回收靠丢弃页 + memslot 变更)**: **支持 (附前提约束)**
  - 正面证据: Firecracker 对全部 Guest RAM (含 `virtio-mem`) 落地了 H1, 运行期零 guest RAM `munmap` (`firecracker/src/vmm/src/vstate/memory.rs:305-317`, `firecracker/src/vmm/src/vstate/vm.rs:492`), 由此实现无锁零引用计数 `GuestMemorySlice` (`firecracker/src/vmm/src/vstate/memory_slice.rs:34-36`).
  - 边界与警示: (1) Firecracker 不支持启动后未知上限的 ACPI DIMM 热插; (2) `mprotect(PROT_NONE)` 虽保留 VA 但会导致误访问者 SIGSEGV (`firecracker/docs/memory-hotplug.md:291-295`); (3) 热插拔设备自身内存 (`virtio-pmem`, VFIO BAR) 独立于 `GuestMemoryMmap` 并执行运行期 `munmap` (`firecracker/src/vmm/src/vfio.rs:1255-1279`, `firecracker/src/vmm/src/devices/virtio/pmem/device.rs:260-290`).
- **H2 (无优先级叠加, 宿主区域构造不重叠, BAR 窗口约束 + 对称冲突排除)**: **部分支持**
  - 正面证据: Firecracker 同样抛弃 QEMU FlatView/优先级叠加, 以 `ResourceAllocator` 静态隔离 DRAM, `mmio32`, `mmio64`, `past_mmio64` (`firecracker/src/vmm/src/vstate/resources.rs:43-91`), 并验证了 VFIO BAR 用拆段 `mmap` 替代叠加来陷入 MSI-X 表可行 (`firecracker/src/vmm/src/vfio.rs:857-1038`).
  - 间接支持对称排除: Firecracker BAR 重定位采用逐个 `ExactMatch` 申请而非整体纯函数求解码集, 导致无法交换两个 BAR 地址 (`firecracker/src/vmm/src/vfio.rs:1096-1128`, `firecracker/docs/device-passthrough.md:288`), 反证 H2 整体解码思路更有优势.
- **H3 (采用 `vm-memory 0.18` 作为访问层, 自有模型负责布局, 事务与记录)**: **部分支持 (需警惕其边界缺陷)**
  - 正面证据: Firecracker 已在生产代码采用 `vm-memory 0.18.0`, 并在外层包 `GuestRegionMmapExt` 承载自有区域类型, slot 与 `plugged` 模型 (`firecracker/src/vmm/Cargo.toml:56-59`, `firecracker/src/vmm/src/vstate/memory.rs:38,399-411`).
  - 反面警示: Firecracker 在热路径 (自建 `GuestMemorySlice(Mut)`), 内存所有权 (自建 `RawGuestRegionMmap` 做 2 MiB 对齐与 `Drop`), 以及 I/O 脏页跟踪 (Clippy 禁用 `vm-memory` 4 个 `ReadVolatile` 方法) 三处均绕开了 `vm-memory` (`firecracker/src/vmm/src/vstate/memory_slice.rs:30-135`, `firecracker/src/vmm/src/vstate/memory.rs:106-317,382`, `firecracker/src/vmm/clippy.toml:9-20`). 提示我们仅把 `vm-memory` 当兼容层/基础原语, 不依赖其读路径标脏行为.
- **H4 (slot ID 与 GPA 分配作为记录重放, 不在恢复时重算)**: **部分支持 (GPA 支持, slot ID 相反)**
  - GPA 方面支持: 全部区域 GPA, `virtio-mem` 基址, `pmem` 基址及 4 个地址分配器状态均序列化并原样重放 (`firecracker/src/vmm/src/vstate/memory.rs:1224`, `firecracker/src/vmm/src/vstate/resources.rs:117-126`, `firecracker/src/vmm/src/devices/virtio/pmem/persist.rs:22`).
  - Slot ID 方面反对/不同做法: Firecracker 不持久化 KVM slot ID, 恢复时由 `next_kvm_slot` 顺序重算 (`firecracker/src/vmm/src/vstate/vm.rs:555-577`); 且 GSI 分配器特意不持久化而由设备重放, 以免篡改快照造成分配器与设备状态不一致 (`firecracker/src/vmm/src/vstate/resources.rs:114-115`). 推断: 若采用 H4 记录 slot ID, 必须配备反序列化一致性校验.
- **H5 (vIOMMU 映射表是 guest 驱动的独立状态, 不并入主内存图)**: **不足以判断**
  - 证据: Firecracker 明确不支持 `virtio-iommu` (`firecracker/docs/device-passthrough.md:295`), 无相关实现代码.

## 问题清单之外的新发现
- **Kani 形式化验证在内存热路径的实用切分**: Firecracker 已在 `memory_slice.rs` (`verify_dirty_pages`), `memory.rs` (`verify_set_bits`) 及 `iovec.rs` 集成 `#[cfg(kani)]` 证明并在 CI 门禁运行 (`firecracker/src/vmm/src/vstate/memory_slice.rs:309-358`, `firecracker/src/vmm/src/vstate/memory.rs:3179-3216`, `firecracker/src/vmm/src/devices/virtio/iovec.rs:1085-1360`, `firecracker/docs/formal-verification.md:13-45`). 其做法是把纯位图/范围算术与 I/O 外壳分离, 用 `#[kani::stub]` 桩化跨层调用, 可直接作为我们 M3 形式化产物的参考模板.
- **Linux 6.18+ KVM `irqchip` SRCU 启动性能陷阱与 `KVM_CREATE_VM` `EINTR` 重试**: Linux 6.18 起 `kvm_io_bus_register_dev` 异步发起 SRCU 宽限期, 若在创建 irqchip 后再注册 memslot 会阻塞数十毫秒等待宽限期结束 (`firecracker/src/vmm/src/vstate/vm.rs:234-239`); 此外高负载下 `KVM_CREATE_VM` 可能无信号假返 `EINTR`, 需指数退避重试 (`firecracker/src/vmm/src/vstate/vm.rs:175-209`).
- **跨组件快照投影一致性纯函数校验 (`validate_layout`)**: `VirtioMemState::validate_layout` 在恢复入口用纯逻辑验证设备 `plugged_blocks` 按 `blocks_per_slot` 归约后必须逐位等于 `GuestMemoryRegionState.plugged` (`firecracker/src/vmm/src/devices/virtio/mem/persist.rs:38-94`, `firecracker/src/vmm/src/persist.rs:356-363`), 提供了在纯决策层静态守护不变量 I2/I6 的具体范例.
- **`SharedMemfd` 单文件布局对热升级的启发**: `MemfdBacking` 将多段不连续 GPA 的 DRAM 与 `virtio-mem` 按快照文件偏移紧排进单个 sealed memfd (`firecracker/src/vmm/src/vstate/memory.rs:1040-1100,1613-1650`), 使 "内存快照" 与 "fd handover 热升级" 共享同一份偏移布局描述, 显著降低双套格式维护成本.

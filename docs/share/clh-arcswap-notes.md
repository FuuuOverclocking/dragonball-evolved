# Cloud Hypervisor `ArcSwap` 内存架构的根本局限与能力差

本文基于对 Cloud Hypervisor (`/code/dragonball-evolved/.references/cloud-hypervisor`)、QEMU (`/code/dragonball-evolved/.references/qemu`)、`vm-memory` / `arc-swap` 源码以及本项目 `memlab` 实测数据的核验, 梳理出可直接用于技术分享与深度 Q&A 的完整论证材料.

---

## 1. 核心诊断: 为什么 `ArcSwap<GuestMemory>` 撑不起动态内存 VMM

在动态 VMM 内存管理中, 任何一次内存布局或映射演进都必须同时回答三个正交问题:

- **P1 发布 (Publication)**: 如何让 vCPU、设备 Worker 与外部进程看到新视图;
- **P2 虚拟地址寿命 (VA Lifetime)**: 如何保证宿主机虚拟地址不在读者访问期间被 `munmap`;
- **P3 排空屏障 (Drain Barrier)**: 写者如何**确切等待并确认** "所有持有旧视图的短读者、所有跨异步等待的在途 I/O、以及所有外部投影 (KVM / VFIO / vhost-user) 均已退出目标区间", 然后才在控制面安全执行不可逆卸载 (`delete_memslot`、`munmap`、打洞或关闭后备 fd).

Cloud Hypervisor 的 `GuestMemory` 封装了 `GuestMemoryAtomic<GuestRegionCollection<GuestRegion>>` (`vm-allocator/src/guest_memory.rs:454-460`), 底层即 `ArcSwap<GuestRegionCollection>`. 它在架构上有三个耦合在一起的硬伤:

1. **没有写者排空屏障 (缺 P3)**: `ArcSwap::store` 经 `Debt::pay_all` 把活跃读者借用转为旧 `Arc` 的强引用计数后**立即返回, 永不等待旧读者退出** (`arc-swap-1.9.3/src/debt/mod.rs:81-114`, `vm-memory-0.18.0/src/atomic.rs:145-147`).
2. **长寿命 I/O 保活粒度绑死在 "整张内存表" 上**: 异步设备做一笔普通 I/O 就要克隆整张 `Arc<GuestRegionCollection>`, 把全机所有互不相干的 `GuestRegion` 绑在同一根引用计数上.
3. **把内核卸载副作用塞进 `GuestRegion::drop`**: KVM memslot 删除 (`vm.remove_user_memory_region`) 与槽位归还写在 `Drop` 里 (`vm-allocator/src/guest_memory.rs:388-441`), 导致卸载发生的**时机不可等待、所在线程完全随机**.

这三个设计叠加, 直接把 Cloud Hypervisor 逼进了一条架构死胡同:

> **进了 `GuestMemory` (`ArcSwap`) 的区域就永远退不出来; 想退得出来的区域就绝不能进 `GuestMemory`.**

---

## 2. 源码铁证与完整推演: 全仓 `0` 调用的 `GuestMemory::remove_region`

不需要假设恶意 guest, 也不需要构造冷门竞态, 光看 Cloud Hypervisor 源码里的公开事实就能直接破题:

- **铁证 1**: `GuestMemory::remove_region` 在 `vm-allocator/src/guest_memory.rs:499-518` 中完整实现, 但在全仓 20 万行非测试代码中是 **`0` 调用** (`add_region` 全仓仅在启动初始化 `vmm/src/memory_manager.rs:2476` 与 ACPI RAM 扩容 `vmm/src/memory_manager.rs:3017` 两处调用, 只增不减).
- **铁证 2**: 当 100% 正常的 Linux guest 离线内存并触发 ACPI `_EJ0` 弹出时, `vmm/src/memory_manager.rs:836-838` 只能打印:
  `warn!("Ejection of memory not currently supported");`

### 正常 Linux Guest 下的死结推演

假设一台完全守规矩的 Linux guest 有两块区域: **区域 A (普通启动内存)** 与 **区域 B (一块早已在 guest 内卸载干净、上面没有任何 I/O 的待拔除区域, 如热插 DIMM 或持久内存盘)**. 此时 `virtio-blk` 正在对**普通启动内存 A** 做常规的异步磁盘读写:

1. **T1 (区域 A 上的常规 I/O 锁死整张表)**:
   `virtio-blk` 提交 `io_uring` 请求时调用 `self.mem.memory().into_inner()` (`virtio-devices/src/block.rs:356-362`), 将**整张 `Arc<GuestRegionCollection>`** 存入 `GuestMemoryTarget` (`block/src/io/request.rs:492-498`, `block/src/io/async_io/guest_memory_target.rs:54-100`). 尽管这笔 I/O 只碰区域 A, 却连带持有了区域 B 的 `Arc<GuestRegion>`.
2. **T2 (控制面尝试调用 `remove_region(B)`)**:
   `ArcSwap::replace` 换入不含 B 的新表并**立即返回** (`guest_memory.rs:508-509`), 随后同步回调 `GuestMemoryNotification::region_removed`, 立即撤销 B 的 VFIO DMA 映射 (`vmm/src/device_manager.rs:902-910`) 与 `vhost-user` 内存表 (`virtio-devices/src/vhost_user/vu_common_ctrl.rs:182-185`).
3. **T3 (控制面失控与多视图撕裂窗口)**:
   由于区域 A 上的慢盘 `io_uring` 尚未返回 CQE, 旧 `Arc<GuestRegionCollection>` 引用计数不为 1, **区域 B 的 `GuestRegion::drop` 根本不会执行**:
   - `remove_region(B)` 已经向控制面返回 `Ok`, VFIO 也已 unmap, 但 **B 的 KVM memslot 依然在线、底层文件或大页仍被 `mmap` 占用、GPA 与 slot ID 均无法复用**;
   - 控制面没有任何屏障机制能获知或等待 B 何时真正完成卸载.
4. **T4 (数据面 Worker 线程随机炸雷)**:
   数百毫秒后, 区域 A 上的慢盘 `io_uring` 完成并释放 `GuestMemoryTarget`, **`virtio-blk` 数据面线程**恰好成为最后一个 drop 旧 `Arc` 的线程, 当场在磁盘 I/O 线程里触发 B 的 `GuestRegion::drop` (`guest_memory.rs:388-441`):
   - 在数据面热路径上同步执行阻塞的 `KVM_SET_USER_MEMORY_REGION` 删槽 ioctl (内核执行两轮 `synchronize_srcu_expedited` 并清刷 EPT) 与 `munmap`, 直接卡顿全盘 I/O;
   - 若内核返回错误, `guest_memory.rs:407` 直接 `process::exit(1)` 杀死整台 VM.

### Q&A 追问封堵: "如果改成单区域 `Arc`, 让写者轮询 `Arc::strong_count == 1` 当屏障呢?"

即便把 `Arc` 拆细到每个区域各自一根引用计数、由写者自旋/轮询 `strong_count == 1` 拼凑 P3 屏障, 依然走不通:

- **多核读热路径缓存行争用崩塌**: 每次短访存都在同一个 `Arc` 原子计数缓存行上并发 `fetch_add` / `fetch_sub`. 在 192 核 Xeon (`memlab` S3c) 实测中:
  - `1` Worker: `20.9 ns/iter`
  - `4` Workers: `355 ~ 415 ns/iter`
  - `16` Workers: **`1766 ~ 1929 ns/iter`** (退化约 **90 倍**; 而轻量 QSBR 在 1~16 核下全程稳定在 **`8.08 ~ 8.14 ns/iter`**, 相差约 **220 倍**).
- **析构线程依旧失控**: 只要最后一次释放可能落在设备 Worker 线程而非控制面, 内核卸载副作用与错误处理就仍然失控.

---

## 3. 相对于 QEMU 的 5 项真实能力差 (功能缺失与残缺)

QEMU 之所以能完整支持各类动态内存特性, 是因为它用 **`FlatView` RCU (短临界区宽限期) + `mr->owner` 引用计数 (长寿命映射租约) + `MemoryListener` 同步通知** (`qemu/system/memory.c:293-321,1085-1175`) 构成了真正的 P3 排空屏障.

反观 Cloud Hypervisor, 受困于 "进 `GuestMemory` 就退不出、想退得出就不能进 `GuestMemory`", 产生了 **5 项真实的功能缺失或残缺**:

### 能力差 1: 区域级内存热拔与大页配额归还缺失 (ACPI DIMM Hot-Unplug)

- **QEMU 能力**: 支持完整的 `device_del pc-dimm` -> guest 离线内存并触发 ACPI `_EJ0` -> 排空后删 KVM memslot、解绑 VFIO/vhost-user -> `object_del memory-backend-*` 关闭后备 fd. 在生产云环境中可**整块释放 `1 GiB` `hugetlbfs` 大页池配额或独立文件后备**, 归还宿主机调度给其他租户.
- **CLH 缺失**: `remove_region` 0 调用, `_EJ0` 直接打印不支持 (`vmm/src/memory_manager.rs:837`), 最终整个 ACPI 内存热插机制被标记弃用. 任何扩容加入 `GuestMemory` 的 `GuestRegion` 直到 VM 销毁前都无法卸载或关闭 fd.

### 能力差 2: `virtio-mem` 动态分槽 (`dynamic-memslots`) 缺失 -- 超大弹性规格的元数据税

- **QEMU 能力**: QEMU 8+ 支持 `virtio-mem` 的 `dynamic-memslots=on` (`qemu/hw/virtio/virtio-mem.c:87,376-460,1348-1397`), 将大跨度弹性区间 (例如启动 4 GiB、最大 512 GiB) 按 `>= 1 GiB` 切槽: **槽内有块插入才创建 KVM memslot, 整槽拔空立即删除 KVM memslot**.
  - 未激活的数百 GiB 零 KVM 内核 `rmap` 与迁移 `dirty_bitmap` 开销;
  - 整槽拔空后硬件 EPT 映射彻底拆除, 严格兑现 `VIRTIO_MEM_F_UNPLUGGED_INACCESSIBLE`.
- **CLH 缺失**: 运行期无法对 `GuestMemory` 动态拆槽与删槽, 只能在启动时把整个 `hotplug_size` **一次性注册为单个永久的超大 `GuestRegion` 和单个 KVM memslot** (`vmm/src/memory_manager.rs:2456-2478`). 即使只插了 2 GiB, 内核与迁移位图也要长期背负全量 512 GiB 的槽位元数据开销, 且空槽永远拆不掉 EPT.

### 能力差 3: `virtio-pmem` 与 PCI BAR 沦为 "二等公民" -- DAX 零拷贝 DMA 与 P2P DMA 断裂

- **QEMU 能力**: `virtio-pmem` 与 PCI MMIO BAR 同普通 RAM 一样进入统一的 `FlatView`. Linux guest 以 `-o dax` 挂载 `/dev/pmem0` 并 `mmap` 文件后, 可直接将该地址交给 `virtio-net` 发包 (`sendfile` / socket `send`)、交给 `virtio-blk` 做 `O_DIRECT`、或交给 VFIO 设备做零拷贝与 P2P DMA; 热拔时由引用计数排空在途 DMA 后安全 `munmap`.
- **CLH 残缺**: 为了让 `virtio-pmem` 支持 PCI 热拔 (`is_removable() -> true`, `virtio-devices/src/pmem.rs:432`), CLH **不敢把它放进 `GuestMemory`** (否则会被普通 RAM 上的 `virtio-blk` 整表 `Arc` 拖死), 只能将 `GuestRegion` 私有藏在 `struct Pmem { _mapping: GuestRegion }` 中 (`vmm/src/device_manager.rs:3693-3739`, `pmem.rs:268`).
  - **后果**: `virtio-pmem` 仅有 KVM memslot (仅供 vCPU 直接读写), **对 `virtio-blk`、`virtio-net`、`vhost-user` 以及无 vIOMMU 的 VFIO 完全不可见** -- guest 对 DAX 文件发起任何网络或块设备零拷贝 I/O 都会直接遭遇 `InvalidGuestAddress` 失败.

### 能力差 4: 动态共享内存窗口 (`virtio-fs` DAX / `virtio-gpu` blob / `vhost-user` `SHMEM_MAP`) 被迫砍掉

- **QEMU 能力**: 支持在固定 BAR 窗口内由后端守护进程运行期高频发起 `SHMEM_MAP` / `SHMEM_UNMAP`, 动态将宿主不同文件切片或 GPU `dmabuf` blob 映射进窗口子区间, 用完即安全撤销或替换.
- **CLH 缺失**: 动态子区间替换是 P3 排空屏障最严苛的场景. CLH 早年曾尝试实现 `virtio-fs` DAX, 最终在 `#3889` **彻底移除了 DAX 支持** (`release-notes.md:3321`, `docs/fs.md:95-98`), 代码中仅残留恒为 `None` 的 `VirtioSharedMemoryList` 空壳 (`virtio-devices/src/vhost_user/fs.rs:62,250`, `generic_vhost_user.rs:51`), 至今不支持通用 `vhost-user` `SHMEM_MAP/UNMAP` 与 `virtio-gpu` host blob 映射.

### 能力差 5: `virtio-iommu` 对本进程模拟设备异步 DMA 的 `UNMAP` 缺乏排空保证

- **协议要求**: guest 内核结束 DMA 后发送 `VIRTIO_IOMMU_T_UNMAP(iova)`. 一旦收到 VMM 回复成功, guest 会立即将该物理页归还伙伴系统并重分配给其他进程; 若宿主侧在途异步 I/O 尚未排空并继续写回旧 GPA, 将直接破坏 guest 内存.
- **CLH 残缺**: 对挂在 `virtio-iommu` 下的本进程模拟设备 (如 `virtio-blk`), 提交 `io_uring` 时经 `IommuMapping` 翻译出裸 `iovec` 后仅持有整表 `GuestMemory` `Arc`; `virtio-devices/src/iommu.rs:788-805` 处理 `UNMAP` 时仅对外部 VFIO 后端做同步 `unmap` 并从 `BTreeMap` 删除映射条目便立即回复成功, **对本进程模拟设备的在途异步 I/O 没有任何细粒度租约或排空等待**.

---

## 4. 次生工程隐患备查 (仅用于深度 Q&A, 不作主论据)

以下问题同样真实存在于 Cloud Hypervisor 源码中, 但属于 "缺少统一事务状态机导致的工程实现缺陷" (理论上可在不推翻 `ArcSwap` 的前提下通过局部补丁缓解, 因此不放在主演讲线上, 仅留作 Q&A 补充弹药):

1. **`add_region` 先 `ArcSwap::replace` 再调 `void` 回调, 局部失败直接杀整机**:
   `GuestMemory::add_region` (`vm-allocator/src/guest_memory.rs:480-495`) 先发布新表再调无返回值的 `GuestMemoryNotification::region_added` (`guest_memory.rs:445-451`). 一旦 VFIO `dma_mapping.map` 失败 (`RLIMIT_MEMLOCK` 或 IOMMU 配额不足), `vmm/src/device_manager.rs:894-899` 直接 `process::exit(1)` 杀掉整台运行中的 VM (同样的 `process::exit(1)` 遍布 `vdpa.rs:662-667`、`vfio_user.rs:520-526`、`vhost_user/mod.rs:547-566`).
2. **DMA 固定页丢弃失序与缺互斥**:
   `virtio-mem` 拔出在 `virtio-devices/src/mem.rs:516-556` 先调 `discard_memory_range` 打洞、后调 `handler.unmap`, 中途失败不回滚; `vmm/src/config.rs:3843-3854` 未禁止 `balloon` 与 VFIO 共存, 充气打洞会直接撕裂 CPU 与直通 PCIe 设备的物理页视图 (`memlab` F8 已实测内核不会拦截固定页打洞).
3. **裸指针逃逸脱离自动标脏**:
   `GuestMemoryTarget::iovec_for_range` (`block/src/io/async_io/guest_memory_target.rs:26-38`) 抽出裸 `libc::iovec` 交给内核, 绕过 `vm-memory` `AtomicBitmap`, 依赖各设备在完成路径手工补调 `mark_dirty` (`block/src/io/request.rs:544-561`), 极易在新增异步设备时漏标迁移脏页.

---

## 5. 三方架构对照总表

| 维度 | QEMU | Cloud Hypervisor (`ArcSwap`) | Dragonball Evolved (`crates/memory`) |
| :--- | :--- | :--- | :--- |
| **唯一事实来源** | 双源可变图 (`MemoryRegion` DAG + `RAMList`), 回调链重 | 分裂: `GuestMemory` 仅管只增 RAM, `pmem`/BAR 被迫私有游离 | 单一不可变 `MemoryMap`, 所有视图均为纯函数投影 + diff |
| **短读者同步与开销** | `FlatView` RCU 宽限期 | `ArcSwap` debt 槽, **无写者排空屏障** | 轻量在线/离线 QSBR, 16 核稳定 `8.1 ns/iter`, 产出 `GracePeriodPassed` |
| **长寿命异步 I/O 保活** | `FlatView` + `mr->owner` (QOM 对象级引用计数) | 抓**整张表 `Arc<GuestRegionCollection>`**, 跨区互相锁死 | 区域 / `virtio-mem` 块级细粒度租约 (`LeaseTable`), 互不阻塞 |
| **卸载副作用执行位置** | 控制面 (BQL / RCU 回收回调) | 随机落在最后释放 `Arc` 的**数据面 Worker 线程 (`Drop`)** | 严格在控制面经 `retire::step` 汇合全部证明后按偏序执行 |
| **失败回滚与故障隔离** | `virtio-mem` plug 可回滚, `MemoryListener` 失败仍 `abort()` | 无回滚, 回调失败直接 `process::exit(1)` 杀 VM | 提交点前任意失败 (`RevokeFailed` / 超时) 纯函数无损回滚 |
| **动态能力覆盖面** | DIMM 热拔、`dynamic-memslots`、`pmem` DAX DMA、`SHMEM_MAP` | **全部受限**: `remove_region` 0 调用、`pmem` 无跨设备 DMA、砍掉 `fs` DAX | 统一基座原生支撑动态分槽、区域热拔、跨设备租约与未来共享窗口 |

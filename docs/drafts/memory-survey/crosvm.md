# crosvm 内存设施调研 (Q5 专项)

> 状态: M0 之后的补充调研报告 (Q5 专项), 引用已逐条核对. 代码基线: `.references/crosvm` commit `9596d8cb7` (2026-12-05).

## 概览

- **核心类型**: `GuestMemory { regions: Arc<[MemoryRegion]>, locked: bool, use_punchhole_locked: bool }` (`crosvm/vm_memory/src/guest_memory.rs:288-292`). 底层匿名 RAM 采用加封 `memfd` (`F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_SEAL`, `crosvm/vm_memory/src/guest_memory/sys/linux.rs:30-41`) 并以 `MAP_SHARED` 映射.
- **无 guest RAM 热插拔 / 无 `virtio-mem`**: `GuestMemory` 构造完成后内部 `Arc<[MemoryRegion]>` 完全不可变, 不提供运行期增删 RAM 区域的 API; 全仓无 `virtio-mem` 实现. 静态 RAM 在 `KvmVm::new` 时注册为 slot `0..num_regions` 且不放入动态槽表 (`crosvm/hypervisor/src/kvm/mod.rs:326-327`), 永远不会被 `remove_memory_region` 删除.
- **两层分离的映射所有权**:
  - 静态 RAM 由 `GuestMemory` (`Arc<[MemoryRegion]>`) 持有, 跨线程/跨进程共享, 运行期永不 `munmap`, 回收只做原地打洞 (`MADV_REMOVE` / `FALLOC_FL_PUNCH_HOLE`).
  - 动态设备内存 (GPU blob、VFIO PCI/Platform BAR、virtio-pmem、virtio-fs DAX、coiommu 等) **不进入 `GuestMemory`** (`crosvm/ARCHITECTURE.md:72-74`), 由主进程 `KvmVm::mem_regions: Mutex<BTreeMap<MemSlot, Box<dyn MappedRegion>>>` 独占拥有 (`crosvm/hypervisor/src/kvm/mod.rs:322-332`), `vm: SafeDescriptor` 按字段顺序排在 `guest_mem` 与 `mem_regions` 之前确保先关 VM fd 再 `munmap`.
- **多进程沙箱结构**: 默认以 `minijail` `fork` (不 `exec`) 将每个设备隔离在独立子进程中 (`crosvm/ARCHITECTURE.md:28-36`, `crosvm/devices/src/proxy.rs:375-388`), 子进程直接继承主进程的 `MAP_SHARED` `GuestMemory` 映射 (HVA 相同) 与受控 fd 列表; 跨进程动态设备映射一律经按权限切分的 `Tube` IPC 交由主进程执行 `mmap` / `munmap` / KVM ioctl (`crosvm/ARCHITECTURE.md:47-57`, `crosvm/src/crosvm/sys/linux.rs:4188-4208,4995-5014`).

## Q5 视图发布与回收 (并发协议)

### P1 发布

- **做法**:
  - **Guest RAM 静态发布**: 启动前在主进程构造不可变 `GuestMemory` (`Arc<[MemoryRegion]>`), 静态设备经 `fork` 继承相同 `MAP_SHARED` 映射并持克隆的 `GuestMemory`; 热插拔 PCI 设备由预 fork 的 `JailWarden` 子进程继承; 外部 `vhost-user` 后端仅在 `activate` 时经 `SET_MEM_TABLE` 收到一次全量 memfd 表 (`VhostUserFrontend` 未协商 `CONFIGURE_MEM_SLOTS`, 后端 `add_mem_region` / `remove_mem_region` 为 `//TODO` 占位).
  - **动态设备内存只向 KVM (与可选 `virtio-iommu`) 发布**: 请求方经 `Tube` 发 `VmMemoryRequest::RegisterMemory` (或 `FsMappingRequest::CreateMemoryMapping`) 到主进程 `vm_memory_handler_thread` (或主控制循环):
    - **模式 A (`DynamicMapping`)**: 主进程 `mmap` -> `KvmVm::add_memory_region` (`KVM_SET_USER_MEMORY_REGION`, 移交 `Box<dyn MappedRegion>` 给 `KvmVm.mem_regions`) -> 若启用 `iommu_client`, 同步发 `VfioDmabufMap` 给 `virtio-iommu` 进程 (由其在自身进程再 `mmap` 一份; 失败则调 `vm.remove_memory_region` 回滚) -> 回复 `VmMemoryResponse::RegisterMemory`.
    - **模式 B (`FixedMapping` / DAX arena)**: 启动或首次映射前预建匿名 `MemoryMappingArena` 并注册单个 KVM memslot; 运行期调用 `vm.add_fd_mapping` -> `MemoryMappingArena::try_add` 在主进程以 `MAP_SHARED | MAP_FIXED | MAP_NORESERVE` 覆盖目标子区间 (不改 KVM memslot), 再回复 `Ok`.
  - **跨进程多读者不存在运行期 RAM 视图更新**: 其他沙箱设备进程永远不映射也不访问 `KvmVm.mem_regions` 中的动态设备区 (`crosvm/ARCHITECTURE.md:73-74`), 因此不需要跨进程广播视图替换.
- **证据**:
  - `crosvm/vm_memory/src/guest_memory.rs:288-292` (`GuestMemory` 不可变 `Arc<[MemoryRegion]>`)
  - `crosvm/ARCHITECTURE.md:28-36,47-57,70-76` (`fork` 继承 `GuestMemory`, 窄权限控制套接字, 设备内存不进 `GuestMemory`)
  - `crosvm/hypervisor/src/kvm/mod.rs:322-332,739-793,968-985` (`KvmVm::mem_regions`, `add_memory_region`, `add_fd_mapping`)
  - `crosvm/vm_control/src/lib.rs:856-942` (`RegisterMemory` 主流程与 `VfioDmabufMap` 失败回滚)
  - `crosvm/base/src/sys/linux/mmap.rs:750-781` (`MemoryMappingArena::try_add` `MAP_FIXED` 覆盖与 `mem::forget`)
  - `crosvm/src/crosvm/sys/linux.rs:4188-4208,4995-5014` (`vm_memory_handler_thread` 同步串行处理 `VmMemoryRequest`)
  - `crosvm/devices/src/virtio/vhost_user_frontend/mod.rs:141-151,240-257,449-462` (`SET_MEM_TABLE` 一次性发送, 不启用 `CONFIGURE_MEM_SLOTS`)
  - `crosvm/devices/src/virtio/vhost_user_backend/handler.rs:725-742` (`add_mem_region` / `remove_mem_region` 占位)

### P2 生命周期

- **做法**:
  - **Guest RAM 永不运行期 `munmap`**: 所有引用方持 `GuestMemory` (`Arc<[MemoryRegion]>`), 仅在进程退出或 VM 销毁 (`KvmVm` 先关 `vm` fd 再 drop `guest_mem`) 时随最后一个 `Arc` 析构调 `munmap`. `GuestMemory::remove_range` 只释放物理页不解除 VA 映射.
  - **动态设备内存由主进程 `KvmVm` 独占 `Box<dyn MappedRegion>` 所有权并控制 `munmap` 时机**:
    - 模式 A (`DynamicMapping`): `VmMemoryRequest::UnregisterMemory` 在主进程 `vm_memory_handler_thread` 中调用 `KvmVm::remove_memory_region(slot)`: 先持 `mem_regions` 锁执行 `KVM_SET_USER_MEMORY_REGION(memory_size=0, userspace_addr=null)`, 待 KVM 内核完成 SRCU 同步与 SLAT TLB 刷新返回后, 再回收 slot 并从 `BTreeMap` 取出 `Box<dyn MappedRegion>` 返回; 调用方 `Ok(_)` 立即在主进程内 `Drop` 触发 `MemoryMapping::drop` (`libc::munmap`) 或 Vulkan 解除映射. (例外: 仅限主进程内的 `ExternalMapping` 无自定义 `Drop`, 由 `virtio-gpu` 在收到 IPC `Ok` 后调用 `self.rutabaga.unmap` 完成释放.)
    - 模式 B (`FixedMapping` / DAX arena): `vm.remove_mapping` 调用 `MemoryMappingArena::remove` -> `try_add(offset, size, Protection::read(), None)`, 以 `PROT_READ | MAP_SHARED | MAP_FIXED | MAP_ANONYMOUS | MAP_NORESERVE` 原子覆盖原 VMA 而非 `munmap` 留洞; 整个 arena 直到 `KvmVm` 销毁时才一次 `munmap`.
  - **执行位置**: 除沙箱 `virtio-balloon` 在 `--lock-guest-memory` 下在 balloon 子进程本地执行 `MADV_REMOVE` 与 `vmm-swap` 在独立 `swap monitor` 子进程线程池执行 `MADV_REMOVE` 外, 所有 KVM memslot 撤销与宿主 `munmap` / `MAP_FIXED` 覆盖均在主进程 (`vm_memory_handler_thread` 或主控制循环) 中执行, 不落到随机读者线程.
- **证据**:
  - `crosvm/hypervisor/src/kvm/mod.rs:324-327,857-879,987-996` (`vm` 字段序, `remove_memory_region` 先 ioctl 后交还 `Box<dyn MappedRegion>`, `remove_mapping`)
  - `crosvm/hypervisor/tests/remove_memory.rs:160-189` (删除 memslot 后 guest 立即触发 MMIO exit)
  - `crosvm/vm_control/src/lib.rs:862-866,1046-1088` (`ExternalMapping` 禁远端 peer, `UnregisterMemory` 先删 slot 并 `Ok(_)` 立即 drop, 再 `VfioDmabufUnmap` 或 `remove_mapping`)
  - `crosvm/base/src/sys/linux/mmap.rs:630-639,789-791,840-849` (`MemoryMapping::drop`, `MemoryMappingArena::remove`, `MemoryMappingArena::drop`)
  - `crosvm/devices/src/virtio/gpu/virtio_gpu.rs:1353-1366` (`resource_unmap_blob` 收到 `remove_mapping` 成功后才 `rutabaga.unmap`)

### P3 屏障

crosvm 在不同子系统上采取了**四类局部 P3 屏障**, 同时在多处明确缺少 VMM 侧屏障 (依赖 guest 协议或存在竞态窗口):

- **做法**:
  1. **软件 `virtio-iommu` 导出区域的双向 eventfd 完成屏障 (`BasicMemoryMapper` — 现成 P3 屏障实例, 但当前树中无活跃调用方)**:
     - 客户端通过 `start_export_session` 注册并领回 `fault_event`; 导出 IOVA 时记录进 `ExportState::exported`.
     - 当 guest 发起 `UNMAP` / `DETACH` / 重附着 `ATTACH` 移除任何与 `exported` 重叠的映射时, `BasicMemoryMapper::remove_map` / `reset_domain` 调用 `on_fault()`: 取出 `fault_resolved_event_external` (令 `can_export()` 永久变 `false` 阻断新导出), 触发 `fault_event.signal()`, 并把 `Option<EventAsync>` 返回给 `virtio-iommu`.
     - `virtio-iommu` 的 `request_queue` 任务在向 guest 提交 used ring 与中断**之前**, 异步 `.await` 等待 `fault_resolved_event.next_val()` (同一单线程 executor 上的 `handle_translate_request` 仍继续处理客户端的 `IommuRequest::Release`).
     - 直到客户端停止访问并 drop 该 session 下**全部** `ExportedRegion` (每个 `ExportedRegionInner::drop` 同步发 `IommuRequest::Release`), `exported` 清空后 mapper 才触发 `fault_resolved_event_internal.signal()` 放行 guest 的 `UNMAP`/`DETACH` 完成应答.
     - 局限: VVU 移除后当前树中无任何 PCI 设备开启此路径; 属于协作式信任模型 (`get_mem_regions()` 返回 `MemRegion` 值拷贝, 客户端越权缓存无法拦截); 且单次部分重叠即废止整个 session.
  2. **CoIOMMU <-> `virtio-balloon` 同步 Unpin 屏障**:
     - 配置 CoIOMMU 时, `balloon` 在 `inflate` 与 `page reporting` 调用 `free_memory` 之前, 同步经 `release_memory_tube` 发送 `UnpinRequest` 并阻塞等待 `UnpinResponse`.
     - CoIOMMU `unpin_page(force=true)` 先原子清 `DTTE_ACCESSED_FLAG`, 再 `compare_exchange(DTTE_PINNED_FLAG, 0, SeqCst, SeqCst)`: 仅无活跃 DMA pin 时调用 `VFIO_IOMMU_UNMAP_DMA` 完成硬件 unmap + unpin 并返回 `Success`; 若 CAS 失败 (页仍被 guest pin), 返回 `Failed`, **直接阻断 balloon 丢页**, 守住 I7.
  3. **`vmm-swap` 的 stop-the-world 停机屏障 (方案 (a))**:
     - `VmRequest::Swap(SwapCommand::Enable)` 在主进程依次获取 `VcpuSuspendGuard` (向全部 vCPU 发 `SIGRTMIN+0` 置 `immediate_exit`, 并通过 `GetStates` channel 屏障等所有 vCPU 确认进入 `Suspending`) 与 `ProcessesGuard` (递归扫描 `/proc/<pid>/task/<pid>/children` 对除 `swap monitor` 外全部后代子进程发 `SIGSTOP`, 轮询 `/proc/<pid>/task/*/stat` 直至所有线程进入 `'T'` 状态, 最多重扫 3 轮防并发 fork).
     - 在全部访问者静止窗口内, `swap monitor` 对全进程 UFFD 列表完成 `UFFDIO_REGISTER`, 多线程执行 `copy -> MADV_REMOVE`, 并调用 `worker.channel.wait_complete()` 汇合后才回复主进程释放两个 Guard 恢复运行.
     - 动态热插拔设备在 fork 回调开头调用 `on_process_forked()`, 同步阻塞等待 `swap monitor` 对其新 `uffd` 完成 `UFFDIO_REGISTER` 后才允许触碰 guest RAM.
     - 之后的 `trim` / `swap_out` / `disable(swap_in)` 无需停机屏障 (靠 UFFD MISSING 缺页阻塞 + `PageHandler::ctx` 互斥锁协调).
  4. **跨进程动态设备映射的同步 IPC 屏障 (类比 vhost-user `SHMEM_UNMAP` + `REPLY_ACK`)**:
     - `VmMemoryClient::unregister_memory`、`FsMappingRequest::RemoveMemoryMapping` 与 `vhost-user` `FrontendClient::shmem_unmap` (`want_reply = true`) 均采用同步请求-回复: 主进程在完成 KVM memslot 删除 + `munmap` (或 `MAP_FIXED` 匿名覆盖经 `mmu_notifier` 刷新 EPT) + `VfioDmabufUnmap` 后才回复 `Ok`, 保证设备进程在收到 `Ok` 后底层资源不再被 KVM 访问.
  5. **缺少 P3 屏障的竞态窗口**:
     - **普通 `virtio-balloon` 丢页 (无 CoIOMMU)**: 丢页前不静默 vCPU、不等待在途 virtio / vhost-user 读写结束, 也不校验是否与 `NoIommu` 静态 VFIO 冲突 (配置未禁止两者共存; 推断: 共存时打洞将触发类似 F8 的 CPU / VFIO DMA 视图分裂).
     - **动态设备槽位注销与 VFIO BAR 重映射**: `KvmVm::remove_memory_region` 与 `vfio_pci::commit_bars_mmap` (先全删再全建) **均不抑制/暂停 vCPU**, 过渡期并发访问会落入 MMIO exit (或 `FixedMapping` 匿名零页).
     - **`VfioDmabufUnmap` 未撤销硬件 VFIO DMA**: `handle_unmap_dmabuf` 仅从 `self.dmabuf_mem` 删除并 drop 映射, 不检查也不调用 `vfio_dma_unmap`, 依赖 guest 严格先发 `VIRTIO_IOMMU_T_UNMAP`.
     - **`vmm-swap` 不覆盖外部进程与硬件 DMA**: `SIGSTOP` 与 `uffd_list` 仅覆盖 crosvm 自身 fork 的子进程, 推断外部 `vhost-user` 进程或 VFIO 硬件 DMA 不受此屏障保护 (未注册 UFFD 进程访问已打洞页会静默拿到内核零页).
- **证据**:
  - `crosvm/devices/src/virtio/iommu/memory_mapper.rs:63-126,134-175,288-339,420-442` (`ExportState`, 8 步 fault 协议说明, `remove_map`/`reset_domain`/`release`)
  - `crosvm/devices/src/virtio/iommu.rs:602-637` (`request_queue` 在 `add_used` 前 `.await` `fault_resolved_event`)
  - `crosvm/devices/src/virtio/iommu/ipc_memory_mapper.rs:184-205,330-333` (`ExportedRegionInner::drop` 同步 `release`, `get_mem_regions` 拷贝泄露)
  - `crosvm/devices/src/virtio/balloon.rs:255-292` (`release_ranges` 同步 `UnpinRequest` / `UnpinResponse`)
  - `crosvm/devices/src/pci/coiommu.rs:475-546` (`unpin_page(force=true)` CAS + `vfio_unmap` + 失败阻断 balloon)
  - `crosvm/vm_control/src/lib.rs:1943-1978,2207-2236` (`VcpuSuspendGuard`, `SwapCommand::Enable` 双 Guard 顺序)
  - `crosvm/swap/src/processes.rs:23-89` (`ProcessesGuard`, `SIGSTOP` 冻结策略及注释对比)
  - `crosvm/swap/src/controller.rs:487-519,666-671,833-856,1000-1024` (`on_process_forked`, `register_regions`, `move_guest_to_staging` + `wait_complete`)
  - `crosvm/swap/src/page_handler.rs:141-160` (`MoveToStaging::execute` 先 copy 后 `MADV_REMOVE`)
  - `crosvm/swap/src/userfaultfd.rs:95-108` (未注册 UFFD 进程读出零页的 `SAFETY` 警告)
  - `crosvm/third_party/vmm_vhost/src/frontend_client.rs:80-102` (`shmem_map`/`shmem_unmap` `want_reply = true` + 竞态警告)
  - `crosvm/devices/src/virtio/iommu/sys/linux.rs:105-120` (`handle_unmap_dmabuf` 仅移出 `dmabuf_mem` 未调 `vfio_dma_unmap`)
  - `crosvm/devices/src/pci/vfio_pci.rs:1163-1188` (`commit_bars_mmap` 先批量 unmap 再 map, 无 vCPU 抑制)

### 长寿命读者

- **做法**:
  - **Virtqueue (`SplitQueue` / `PackedQueue`)**: 持有克隆的 `mem: GuestMemory` (`Arc<[MemoryRegion]>`) 与 ring GPA, **不缓存跨调用裸指针**; 每次读写在函数局部调用 `mem.get_slice_at_addr` 获取短生命周期 `VolatileSlice<'_>`, 依赖静态不可变的 `GuestMemory` 保证激活校验后永不失效.
  - **`DescriptorChain` / `Reader` / `Writer`**: 同样持有克隆的 `GuestMemory` + `SmallVec<[MemRegion; 2]>` (GPA 偏移与长度), 按需构造临时 `VolatileSlice<'_>`.
  - **异步 I/O (`cros_async`)**: `Reader::read_to_at_fut` / `Writer::write_from_at_fut` 将 `Arc::new(self.mem.clone())` 向上转型为 `Arc<dyn BackingMemory + Send + Sync>` 移交给后端:
    - `UringReactor`: 把 `Arc<dyn BackingMemory>` 存入 `Ring::ops` 的 `OpData._mem`. 若上层 future 被取消, `cancel_operation` 仅置 `data.canceled = true` 并异步提交 `IORING_OP_ASYNC_CANCEL`, **有意把 `_mem` 留在 `ring.ops` 中直到内核真正回报 CQE 才移除 drop**; 销毁时 `ctx: URingContext` 排第一字段先关 uring fd 并断言 `ring.ops.is_empty()`.
    - `PollSource` / `TokioSource`: 分别由 async 状态机或 `spawn_blocking` 闭包持有 `Arc<dyn BackingMemory>` 至系统调用返回.
  - **软件 IOMMU 导出 (`ExportedRegion`)**: 通过 `Arc<Mutex<ExportedRegionInner>>` 计数, `do_copy` 持锁访问 `GuestMemory`, 最后一个引用 drop 时发 `IommuRequest::Release` 通知 `BasicMemoryMapper`.
- **证据**:
  - `crosvm/devices/src/virtio/queue/split_queue.rs:40-58,119-125` (`SplitQueue` 持 `GuestMemory` 保活注释)
  - `crosvm/devices/src/virtio/descriptor_utils.rs:376-393` (`Arc::new(self.mem.clone())` 传给异步磁盘)
  - `crosvm/cros_async/src/sys/linux/uring_executor.rs:302-326,395-429,744-756,789-794` (`OpData._mem`, `cancel_operation` 延迟释放直到 CQE, `URingContext` 析构序与 `Drop` 断言)
  - `crosvm/devices/src/virtio/iommu/ipc_memory_mapper.rs:184-205` (`ExportedRegion` 引用计数与 `Drop` release)

## 与 Q4 / Q7 / Q8 的相关点

- **Q7 (`virtio-balloon` 丢页与 `LOCK_GUEST_MEMORY`)**:
  - `balloon` 支持 `inflate`、`page reporting` (`VIRTIO_BALLOON_F_PAGE_REPORTING`, 复用同一 `release_ranges` 路径) 与 `ws_reporting` (仅统计不丢页), 未实现 `free_page_hinting`.
  - 因为 Linux 禁止对本进程已 `mlock` 的 VMA 调 `MADV_REMOVE`, 开启 `--lock-guest-memory` 时: 沙箱模式下由未 `mlock` 的 balloon 子进程直接调 `mem.remove_range()` (`MADV_REMOVE`); 非沙箱单进程下置 `use_punchhole_locked = true` 改由主进程对 memfd 调 `fallocate(FALLOC_FL_PUNCH_HOLE)` (`crosvm/vm_memory/src/guest_memory/sys/linux.rs:48-70,87-104`, `crosvm/devices/src/virtio/balloon.rs:846-871`).
  - 细节: `vmm-swap` 依赖 balloon 子进程调 `MADV_REMOVE` 投递 `UFFD_EVENT_REMOVE` 清理 swap 状态, 而 `swap monitor` 自身不在 `uffd_list` 中故其 `MADV_REMOVE` 不向自身发 `EVENT_REMOVE`.
- **Q8 (VFIO / IOMMU)**:
  - `VfioWrapper` 走硬件 `VFIO_IOMMU_MAP_DMA` / `VFIO_IOMMU_UNMAP_DMA` 同步返回, 不支持 `export` 也不支持 `DETACH` (`crosvm/devices/src/virtio/iommu/sys/linux/vfio_wrapper.rs:102-132`, 因 VFIO 无法按单设备脱离 group).
  - GPU dmabuf 配合 `virtio-iommu` 时必须关闭 prepared arena (`DynamicPerMapping`), 经主进程向 `virtio-iommu` 进程转发 `VfioDmabufMap` / `VfioDmabufUnmap` (`crosvm/vm_control/src/lib.rs:833-840,911-936,1053-1075`).

## 已知缺陷与痛点

- **`ExportedRegion` 两处实现 bug** (`crosvm/devices/src/virtio/iommu/ipc_memory_mapper.rs:214-222,314-328`): `ExportedRegion::new` 在 `export()` 成功后若 `mem.is_valid_range` 校验失败直接 `bail!` 而不调 `release()`, 永久泄漏导出记录; `is_valid()` 持有 `self.inner.lock()` 时再次调 `self.inner.lock()` 触发自锁死锁.
- **软件 IOMMU fault 屏障对客户端崩溃脆弱** (`crosvm/devices/src/virtio/iommu.rs:625-632`, 推断: 多客户端共享 `request_tx` 时若其中一个崩溃, `fault_resolved_event.next_val().await` 将永久挂起整个 guest `virtio-iommu` 请求队列; 单客户端崩溃则会令 `handle_translate_request` 退出进而终止整个 `virtio-iommu` worker).
- **`virtio-gpu` `unref_resource` 吞错继续 `rutabaga.unmap`** (`crosvm/devices/src/virtio/gpu/virtio_gpu.rs:1137-1148`): 与 `resource_unmap_blob` (`:1353-1365`, 失败即返回) 不同, `unref_resource` 在 `remove_mapping` 失败时仅记 `error!` 日志便继续 `self.rutabaga.unmap(resource_id)`, 推断若使用 `ExternalMapping` 会留下悬空 KVM memslot.
- **`PrepareSharedMemoryRegion` 与 `virtio-iommu` 不兼容** (`crosvm/vm_control/src/lib.rs:836-840`): `TODO(b/323368701)` 强制 `assert!(iommu_client.is_none())`.
- **`VfioDmabufUnmap` 不撤销活跃 VFIO DMA** (`crosvm/devices/src/virtio/iommu/sys/linux.rs:105-120`): 直接 drop dmabuf 映射而未校验是否仍有 `vfio_dma_map`.
- **Linux UFFD 注销后残留 `UFFD_EVENT_REMOVE`** (`crosvm/swap/src/controller.rs:599-603`): `BUG(b/272620051)` 记录内核在 `UFFDIO_UNREGISTER` 之后仍可能投递残留 `UFFD_EVENT_REMOVE`.
- **`vmm-swap` 依赖 `SIGSTOP` 冻结沙箱进程** (`crosvm/vm_control/src/lib.rs:2220-2221`, `crosvm/swap/src/processes.rs:23-35`): `TODO(b/253386409)` 注明因此不支持 `--disable-sandbox`, 且不能保护外部 `vhost-user` 进程或硬件 VFIO DMA.
- **`KvmVm::add_memory_region` 仅查与 `guest_mem` 重叠** (`crosvm/hypervisor/src/kvm/mod.rs:751-757`): 未维护动态槽 GPA 索引, 动态槽重叠仅靠上层分配器与 KVM `-EEXIST`.
- **`vhost-user` `reset()` 未清理 `SHMEM_MAP`** (`crosvm/devices/src/virtio/vhost_user_frontend/mod.rs:486-488`): `TODO` 注明尚未实现规范要求的 reset 自动 unmap.
- **`MADV_REMOVE` vs `FALLOC_FL_PUNCH_HOLE` 统一 `TODO` 隐藏与 `vmm-swap` 的冲突** (`crosvm/vm_memory/src/guest_memory/sys/linux.rs:49-50`): 推断若将 `remove_range` 全改为 `fallocate(PunchHole)`, 将不再触发 `vmm-swap` 依赖的 `UFFD_EVENT_REMOVE`.

## 对方案 (a)(b)(c)(d) 的归类与对我们的含义

- **方案归类**: crosvm **不是**通用的 RCU/宽限期回收方案 (c), 而是 **"静态 RAM 方案 (d) + 动态设备内存借 KVM SRCU / `MAP_FIXED` 覆盖 + 局部特化 P3 屏障 (方案 (a) 停机 / eventfd 等待 / 同步 Unpin)"** 的组合:
  - 对 Guest RAM: 比 Cloud Hypervisor 更彻底的 **(d)** — `GuestMemory` 为启动后完全不可变的 `Arc<[MemoryRegion]>`, 无热插拔、无 `virtio-mem`、零运行期 `munmap`, 回收全靠 `MADV_REMOVE` / `PUNCH_HOLE` 原地打洞.
  - 对动态设备内存: 与 Firecracker / Cloud Hypervisor 同样将设备内存剥离出 `GuestMemory`, 仅由主进程 `KvmVm` 拥有, 回收仅依赖 KVM SRCU 或 `MAP_FIXED` (`mmu_notifier`), **不走通用的读者视图替换**.
  - 对真正需要 P3 屏障的场景, crosvm 逐个打了补丁: `vmm-swap` 回退到最重的 **(a) stop-the-world (`VcpuSuspendGuard` + `SIGSTOP`)**; CoIOMMU + balloon 加了同步 `UnpinRequest` 屏障; 软件 `virtio-iommu` export 设计了双向 eventfd 屏障 (但已无调用方且留有泄漏/死锁/挂起缺陷).
- **与 QEMU / Cloud Hypervisor / Firecracker 对比** (对照 `docs/drafts/memory-survey.md:81-95`):
  - 在 **RAM 收缩不 `munmap` VA** 这点上, 四大 VMM (QEMU `RAM_RESIZEABLE`/`virtio-mem`、Cloud Hypervisor、Firecracker、crosvm) 达成 4/4 一致 — 强力支持我们让 RAM 采用 **(d)** (预留 VA + 原地打洞) 消除 P2.
  - 在 **P3 屏障** 上, crosvm 是极佳的反面与正面教材:
    - 一旦出现真正的跨访问者回收 (`vmm-swap`、CoIOMMU balloon、软件 IOMMU export), 仅靠静态 `Arc` 或方案 (d) 立刻不够用, 必须补上显式 P3 屏障.
    - 但 crosvm 为每个场景各自发明一套机制 (`SIGSTOP` / `UnpinRequest` / `fault_resolved_event` / `Tube` RPC), 既无法统一推理, 又遗漏了 `NoIommu VFIO + balloon`、`vhost-user + swap`、`VfioDmabufUnmap` 等组合缺口, 且事件等待容易因单客户端故障永久挂起.
  - **对我们 "(c) + (d), 宽限期用 QSBR 实现" 倾向的评估**:
    - **支持证据**:
      1. RAM 采用 (d) 预留 VA + 打洞与四大 VMM 实践一致;
      2. 把所有投影 (KVM / VFIO / vhost-user / 本进程 Worker) 统一建模为 "撤销投影 + 等待屏障后再丢页/`munmap`" 的单一模型, 正好消除了 crosvm 四套割裂屏障带来的组合遗漏 (如 CoIOMMU 有屏障而 NoIommu VFIO 无屏障);
      3. `cros_async::UringReactor` 展示了长寿命异步 I/O 读者在取消时必须保活缓冲直到 CQE 返回的工程铁律 — 对应我们 "(c) 中长寿命读者 (io_uring、virtio ring 缓存) 必须改持细粒度区域引用而非占据宽限期" 的设计原则.
    - **警示 / 反驳点**:
      1. crosvm `BasicMemoryMapper` 的教训说明, 任何等待慢/不可信客户端释放的 P3 屏障都面临单点挂起风险 (违背局部故障就地隔离); 我们的 QSBR 宽限期必须严格限制为**短临界区** (不得跨阻塞 I/O 或跨进程等待), 长寿命操作必须走可独立取消/隔离的引用计数或硬件/内核级撤销 (VFIO `UNMAP_DMA`、KVM SRCU).
      2. crosvm 在 `FixedMapping` (GPU blob / DAX arena) 上用 `MAP_FIXED` 匿名覆盖代替 `delete_memslot + create_memslot` 避免了 S4 测出的 memslot 过渡期 MMIO 空洞 (代价是未同步读看到零页而非 MMIO 陷入), 值得在设备内存区设计时作为备选权衡.
      3. `KvmVm` 借 Rust 类型所有权 (`add_memory_region` 吃进 `Box<dyn MappedRegion>`, `remove_memory_region` 在 ioctl 完成后才归还) 与字段析构序 (`vm` 先于 `mem_regions` 关闭) 把 P2 生命周期编码进类型系统, 与我们的代码品味高度契合.

## 附: 引用抽查记录

从报告各节随机抽取 6 处引用重新打开源码逐行核对: **6/6 通过**.

| # | 引用位置 | 结果 | 核对摘要 |
| :--- | :--- | :--- | :--- |
| 1 | `crosvm/hypervisor/src/kvm/mod.rs:857-879` | 通过 | `remove_memory_region` 持 `mem_regions` 锁先以 `size=0, ptr=null` 调 `set_user_memory_region`, 成功后才回收 slot 并 `regions.remove(&slot)` 交还 `Box<dyn MappedRegion>`. |
| 2 | `crosvm/base/src/sys/linux/mmap.rs:789-791` | 通过 | `MemoryMappingArena::remove` 调用 `self.try_add(offset, size, Protection::read(), None)`, 以匿名只读 `MAP_FIXED` 映射覆盖原 VMA 而非 `munmap`. |
| 3 | `crosvm/devices/src/virtio/iommu.rs:625-635` | 通过 | `request_queue` 在调用 `queue.add_used_with_bytes_written` 与 `queue.trigger_interrupt()` 前异步执行 `fault_resolved_event.next_val().await`. |
| 4 | `crosvm/devices/src/pci/coiommu.rs:487-536` | 通过 | `unpin_page(force=true)` 对 `leaf_entry` 做 `compare_exchange(DTTE_PINNED_FLAG, 0)`, 成功才调 `vfio_unmap`, 失败返回 `NotUnpinned` 并注释说明阻断 balloon 移页. |
| 5 | `crosvm/swap/src/processes.rs:45-74` | 通过 | `freeze_child_processes` 最多 3 轮收集后代 PID, 对除 `monitor_pid` 外的子进程逐一发送 `Signal::Stop` (`SIGSTOP`) 并调用 `wait_process_stopped`. |
| 6 | `crosvm/cros_async/src/sys/linux/uring_executor.rs:410-416` | 通过 | `cancel_operation` 仅置 `data.canceled = true` 并保留 `OpData` (含 `_mem`) 至内核完成操作, 防止取消后悬空访问. |

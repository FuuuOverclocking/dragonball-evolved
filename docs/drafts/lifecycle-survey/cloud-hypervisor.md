# Cloud Hypervisor 生命周期与状态管理深度调研报告 (commit `4ba01039f`)

> 状态: M0 原始调研报告, 由研究子代理生成, 引用未全部人工核对.

> 调研范围: `cloud-hypervisor` (`4ba01039f`), 对照 `/code/dragonball-evolved/docs/drafts/lifecycle-research.md` 中 Q1-Q8 逐项核查源码并提取缺陷与所有权启示.

---

## 1. Q1: 状态空间、`VmCreate` + `VmBoot` vs `VmRestore` 与准入检查

### 1.1 `VmState` 枚举与 `VmState::valid_transition` 转移矩阵

Cloud Hypervisor 的内层 `Vm` 状态定义在 `cloud-hypervisor/vmm/src/vm.rs:336-343`, 共 **5 个变体**, **不存在 `Migrating` 变体**:
- `VmState::Created`
- `VmState::Running`
- `VmState::Shutdown`
- `VmState::Paused`
- `VmState::BreakPoint` (仅用于 `guest_debug` GDB 断点停靠)

迁移动作不在 `VmState` 中表达, 而是在外层 `Vmm` 的所有权包装枚举 `VmOwnership` (`cloud-hypervisor/vmm/src/lib.rs:681-695`) 中通过 `VmOwnership::Migration { migration_worker_handle, vm_info_response, device_manager }` 表达. 迁移期间 `Vmm` 无法访问已按值移交给 `MigrationWorker` 线程的 `Vm`, `vm.info` 直接返回迁移启动前拍下的静态快照 `vm_info_response` (`cloud-hypervisor/vmm/src/lib.rs:2790-2795, 3482-3484`), 因此外部观察到的 `VmState` 仍停留在 `Running` 或 `Paused`.

`VmState::valid_transition(self, new_state)` 定义在 `cloud-hypervisor/vmm/src/vm.rs:346-380` (单测见 `cloud-hypervisor/vmm/src/vm.rs:3267-3310`), 全量转移表如下:

| 当前 `VmState` | 允许的目标 `VmState` (`Ok`) | 拒绝的目标 `VmState` (`Err(InvalidStateTransition)`) | 备注与代码不一致处 |
| :--- | :--- | :--- | :--- |
| `Created` | `Running`、`Paused`、`BreakPoint`、`Shutdown` | `Created` | `Vm::boot` 使用 `Created -> Running` 或 `Created -> BreakPoint` |
| `Running` | `Paused`、`Shutdown`、`BreakPoint` | `Created`、`Running` | `Vm::pause` 使用 `Running -> Paused` |
| `Shutdown` | `Running` | `Created`、`Shutdown`、`Paused`、`BreakPoint` | 实际上 `Vm::shutdown` 之后 `Vm` 即被丢弃, `Shutdown -> Running` 从未被生产路径真正走通 |
| `Paused` | `Running`、`Shutdown` | `Created`、`Paused`、`BreakPoint` | `Vm::resume` 使用 `Paused -> Running` |
| `BreakPoint` | `Created`、`Running` | `Shutdown`、`Paused`、`BreakPoint` | `Debuggable::debug_pause` 先调 `pause()` 再直接赋值 `self.state = VmState::BreakPoint` (`cloud-hypervisor/vmm/src/vm.rs:3148-3154`), 绕过了 `Paused -> BreakPoint` 限制 |

此外, `Vm::shutdown(&mut self)` (`cloud-hypervisor/vmm/src/vm.rs:2025-2046`) 并未调用 `valid_transition`, 而是检查 `if self.state == VmState::Shutdown { return; }` 后直接赋值 `self.state = VmState::Shutdown` (意味着即便在 `BreakPoint` 下调 `Vm::shutdown()` 也会绕过转移表直接进入 `Shutdown`).

### 1.2 `vm.create`、`vm.boot`、`vm.restore`、`vm.shutdown`、`vm.delete` 与 `vmm.shutdown` 的语义差异

Cloud Hypervisor 的生命周期实际由外层 `(Vmm.vm_config: Option<Arc<Mutex<VmConfig>>>, Vmm.vm: VmOwnership)` 与内层 `Vm.state: VmState` 拼凑而成:

1. **`vm.create` (`Vmm::vm_create`, `cloud-hypervisor/vmm/src/lib.rs:2478-2503`)**:
   - **完全不构造 `Vm`, 也不调任何 KVM ioctl**! 此时 `self.vm` 保持 `VmOwnership::None`.
   - 仅检查 `self.vm` 不是 `Migration` 且 `self.vm_config.is_none()` (否则报 `VmAlreadyCreated`), 然后保存 `self.vm_config = Some(...)`, 调用 `pre_create_console_devices(self)` 预创建串口/控制台文件、PTY 或 `LockedUnixListener`, 若开启了 Landlock 则对当前 `vmm` 线程应用 `apply_landlock`.
   - 此时调用 `vm.info` (`cloud-hypervisor/vmm/src/lib.rs:2797-2804`), 因 `vm_config.is_some()` 且 `self.vm` 为 `VmOwnership::None`, 会**凭空合成并返回 `VmState::Created`**.
   - 在此阶段 (`vm_config.is_some()` 且 `VmOwnership::None`), 允许冷热插拔类的 API (`vm_resize`、`vm_add_device`、`vm_add_disk`、`vm_add_net` 等, `cloud-hypervisor/vmm/src/lib.rs:2923-2938, 3016-3021, 3100-3105`) 直接原地修改 `self.vm_config`.

2. **`vm.boot` (`Vmm::vm_boot`, `cloud-hypervisor/vmm/src/lib.rs:2505-2581`; `Vm::boot`, `cloud-hypervisor/vmm/src/vm.rs:2445-2565`)**:
   - 外层要求 `self.vm` 必须是 `VmOwnership::None` (若已是 `Owned(_)` 则直接报 `VmError::VmAlreadyCreated`, 若是 `Migration` 报 `VmMigrating`) 且 `self.vm_config.is_some()` (否则报 `VmMissingConfig`).
   - 在 `vm_boot` 内部一次性执行 `Vm::new(..., snapshot: None)` (构造出的 `Vm` 初始处于 `VmState::Created`, `cloud-hypervisor/vmm/src/vm.rs:659-663`) + `vm.boot()` (`Created -> Running`, 若配置了 `--gdb` 即 `stop_on_boot == true` 则进入 `VmState::BreakPoint`, `cloud-hypervisor/vmm/src/vm.rs:697-707, 2452-2456`).
   - 注意一个死代码矛盾: 内层 `Vm::boot` 开头写了 `if current_state == VmState::Paused { return self.resume()... }` (`cloud-hypervisor/vmm/src/vm.rs:2448-2450`), 看似允许 `boot` 唤醒 `Paused` 的 VM; 但外层 `Vmm::vm_boot` 在 `VmOwnership::Owned(_)` 时一律拒绝并返回 `VmAlreadyCreated` (`cloud-hypervisor/vmm/src/lib.rs:2507`), 因此快照恢复落到 `Paused` 后通过 API 调 `vm.boot` 会报错, 只能调 `vm.resume`.

3. **`vm.restore` (`Vmm::vm_restore`, `cloud-hypervisor/vmm/src/lib.rs:2098-2173, 2631-2696`; `Vm::restore`, `cloud-hypervisor/vmm/src/vm.rs:2567-2607`)**:
   - 要求 `self.vm` 为 `VmOwnership::None` **且** `self.vm_config.is_none()` (不能先 `vm.create` 再 `vm.restore`, 否则报 `VmAlreadyCreated`).
   - 从快照目录读取 `config.json` 与 `state.json`, 校验 CPUID 兼容性, 更新 `console` / `external_fds` (`SCM_RIGHTS`) / `zone_updates`, 构造 `Vm::new(..., Some(&snapshot), ...)` - 因 `snapshot.is_some()`, `Vm` 初始直接落在 **`VmState::Paused`** (`cloud-hypervisor/vmm/src/vm.rs:659-663`).
   - 随后调 `vm.restore(&snapshot, clock_restore_mode)` 恢复 `saved_clock`、加磁盘锁、刷新 `vmgenid` 并启动已处于 parked 态的 vCPU 线程, 存入 `self.vm = VmOwnership::Owned(vm)` (停留在 `Paused`). 若 `restore_cfg.resume == true`, 紧接着调 `self.vm_resume()` 进入 `Running` (`cloud-hypervisor/vmm/src/lib.rs:2679-2683`).

4. **`vm.shutdown` vs `vm.delete` vs `vmm.shutdown`**:
   - **`vm.shutdown`** (`cloud-hypervisor/vmm/src/lib.rs:2709-2719`): 要求 `vm_config.is_some()` 且 `self.vm` 为 `Owned(vm)` (否则分别报 `VmNotCreated` / `VmNotRunning` / `VmMigrating`). 它调用 `self.vm.take_owned_or(...)` **将 `Vm` 从 `Vmm` 移出** (`self.vm` 变回 `VmOwnership::None`), 清空 `self.console_info` 但**保留 `self.vm_config` 及 `serial_socket_listener` / `console_socket_listener` / `*_tcp_listener`**, 调用 `vm.shutdown()` 并析构 `Vm`. **诡异后果**: `vm.shutdown` 完成后因 `self.vm` 已变为 `VmOwnership::None` 而 `self.vm_config` 仍在, 此时调 `vm.info` 返回的状态不是 `Shutdown`, 而是**退回到了 `VmState::Created`** (`cloud-hypervisor/vmm/src/lib.rs:2800-2804`), 且后续可再次调 `vm.boot` 重新实例化新 `Vm`!
   - **`vm.delete`** (`cloud-hypervisor/vmm/src/lib.rs:2855-2878`): 若 `vm_config.is_none()` 直接幂等返回 `Ok(())`; 若 `VmOwnership::Owned(_)` 先调 `self.vm_shutdown()?`; 若 `VmOwnership::Migration` 返回 `Err(VmMigrating)`; 最后把 `console_info`、全部 4 个 socket/TCP listener (触发 UDS unlink) 以及 `self.vm_config` 全部置 `None`, 退回空壳 VMM 状态.
   - **`vmm.shutdown`** (`cloud-hypervisor/vmm/src/lib.rs:2880-2884`, `cloud-hypervisor/vmm/src/api/mod.rs:2147-2163`): 内部调 `self.vm_delete()?`, 成功后由 `ApiAction::request` 闭包返回 `Ok(true)`, 令 `Vmm::control_loop` (`cloud-hypervisor/vmm/src/lib.rs:2373-2375`) `break 'outer` 退出 VMM 主线程继而结束进程.

### 1.3 状态准入检查的分散模式

CH 没有统一的纯函数准入表 `(State, Operation) -> Admit / Reject`, 而是散落在三处:
- 外层 `Vmm` 各 `RequestHandler` 方法手工 `match self.vm` (`Owned` / `Migration` / `None`) 并混杂 `if self.vm_config.is_none()` 与 `if vm.restoring()` 检查 (`cloud-hypervisor/vmm/src/lib.rs:2478-3576`);
- 内层 `Vm` 在 `boot`、`pause`、`resume` 中调 `self.state.valid_transition(new_state)` (`cloud-hypervisor/vmm/src/vm.rs:2458, 2891-2893, 2924-2926`), 而在 `snapshot`、`coredump`、`shutdown`、`debug_pause` 中直接写 `if self.get_state() != VmState::Paused` 等裸判断 (`cloud-hypervisor/vmm/src/vm.rs:2026, 2976, 3149, 3224`);
- HTTP 层 `api_error_status_code` (`cloud-hypervisor/vmm/src/api/http/mod.rs:112-144`) 再通过 `downcast_ref::<VmError>()` 把 `VmNotCreated` 映射为 `404 NotFound`、`VmMigrating`/`VmRestoring` 映射为 `409 Conflict`、而 `InvalidStateTransition` 与 `VmAlreadyCreated`/`VmNotRunning` 全部落入兜底的 `500 InternalServerError`!

---

## 2. Q2: vCPU 暂停/踢出、`Pausable` 设备 Worker 与死锁/竞态模式

### 2.1 `Vm::pause` 与 `Vm::resume` 的精确执行序

- **`Vm::pause` (`cloud-hypervisor/vmm/src/vm.rs:2888-2917`)**:
  1. `self.state.valid_transition(VmState::Paused)?`
  2. `self.activate_virtio_devices()?`: 排空 `DeviceManager.pending_activations` 中已排队的激活请求并释放其 `Barrier`, 防止已写 `DRIVER_OK` 的 vCPU 卡在 `Barrier` 上无法响应暂停信号.
  3. **`self.cpu_manager.lock().unwrap().pause()?`** (注意 CH 中类名叫 `CpuManager` 而非 `VcpuManager`, 位于 `cloud-hypervisor/vmm/src/cpu.rs:2781-2802`): **先停所有 vCPU**.
  4. `self.saved_clock = self.capture_guest_clock()?`: vCPU 静止后立即采集 `kvmclock` 与 vCPU0 `TSC`.
  5. **`self.device_manager.lock().unwrap().pause()?`** (`cloud-hypervisor/vmm/src/device_manager.rs:6435-6460`): **再停所有设备** - 遍历 `DeviceTree` (`HashMap<String, DeviceNode>`, **哈希随机无序**!) 对每个含 `migratable` 的节点调 `pause()` (忽略 `DeviceDisconnected`); 在 `aarch64` 上最后调 `vgic.pause()` 将 GIC/ITS 表刷入 guest RAM.
  6. `self.vm.pause()?`: KVM 下为空操作 (`cloud-hypervisor/hypervisor/src/vm.rs:401-403`), MSHV 下冻结分区.
  7. `self.state = VmState::Paused`.

- **`Vm::resume` (`cloud-hypervisor/vmm/src/vm.rs:2919-2945`)** (严格镜像逆序):
  1. `self.state.valid_transition(VmState::Running)?`
  2. `self.restore_guest_clock()?`: 在 vCPU 运行前恢复 `kvmclock` (快照恢复 `Advance` 模式下还会同步推进 TSC offset 与 `TSC_DEADLINE`).
  3. `if current_state == VmState::Paused { self.vm.resume()?; }` (KVM 空操作).
  4. **`self.device_manager.lock().unwrap().resume()?`** (`cloud-hypervisor/vmm/src/device_manager.rs:6462-6482`): **先恢复所有设备**, 并无条件向 `AcpiGedDevice` 注入一次 `MEMORY_DEVICES_CHANGED | PCI_DEVICES_CHANGED | CPU_DEVICES_CHANGED` 热插拔通知中断 (覆盖离线快照期间可能的拓扑变更).
  5. **`self.cpu_manager.lock().unwrap().resume()?`** (`cloud-hypervisor/vmm/src/cpu.rs:2804-2842`): 对每个 vCPU 调 `KVM_KVMCLOCK_CTRL`, 清零 `vcpus_pause_signalled`, `unpark()` 所有 vCPU 线程并等待 `state.paused` 归零.
  6. `self.state = VmState::Running`.

### 2.2 vCPU 退出 `KVM_RUN`、`immediate_exit` 收敛、慢速 PIO/MMIO 与设备 Worker 驻留模型

1. **vCPU 踢出与 `immediate_exit` 两步收敛 (`cloud-hypervisor/vmm/src/cpu.rs:848-880, 1360-1416, 1718-1738, 2781-2802`)**:
   - vCPU 线程启动时注册空的异步信号安全处理函数 `handle_signal` 到 `SIGRTMIN()` (`cloud-hypervisor/vmm/src/cpu.rs:1360-1363`).
   - `CpuManager::pause()` 先置 `vcpus_pause_signalled.store(true, Ordering::SeqCst)`, 然后 `signal_vcpus()` 分两轮循环: 第一轮对所有 `VcpuState` 发 `pthread_kill(SIGRTMIN())`; 第二轮逐个轮询 `vcpu_run_interrupted.load(SeqCst)`, 每次 `thread::sleep(1ms)`, 每 10ms 重发一次 `SIGRTMIN()`, 满 **1000ms** 报 `Error::SignalAcknowledgeTimeout` (`cloud-hypervisor/vmm/src/cpu.rs:861-881`). 随后第三轮轮询 `while !state.paused.load(SeqCst) { sleep(1ms); }` (此轮无超时!).
   - 内核态正在执行或阻塞在 `HLT` 的 vCPU 被 `SIGRTMIN` 打断, `KVM_RUN` 返回 `-EINTR`, 被 `KvmVcpu::run()` 映射为 `Ok(VmExit::Ignore)` (`cloud-hypervisor/hypervisor/src/kvm/mod.rs:2491-2492`).
   - vCPU 循环回到顶部看到 `vcpus_pause_signalled == true` (`cloud-hypervisor/vmm/src/cpu.rs:1381-1416`): 在 KVM 下锁住 `vcpu`, 设置 `kvm_run->immediate_exit = 1` (`set_immediate_exit(true)`, `cloud-hypervisor/hypervisor/src/kvm/mod.rs:3251-3253`), **再次调用一次 `lock.run()` (`KVM_RUN`)**, 利用内核先执行 `complete_userspace_io` 再检查 `immediate_exit` 返回 `-EINTR` (`Ok(VmExit::Ignore)`) 的机制刷完上一条 PIO/MMIO 的寄存器回写, 随后恢复 `set_immediate_exit(false)`, 置 `vcpu_run_interrupted = true`、`vcpu_paused = true`, 最后在 `while vcpus_pause_signalled.load(SeqCst) { thread::park(); }` 中使用 Rust 标准库 `thread::park()` 原地挂起 (线程不退出).

2. **在途慢路径 PIO/MMIO 如何完成 (`cloud-hypervisor/vmm/src/vm.rs:383-450`, `cloud-hypervisor/vm-device/src/bus.rs:44-57, 134-150, 268-291`)**:
   - CH **没有单线程 `vmm-main` 慢路径转发通道**; 所有 PIO/MMIO 退出都由 vCPU 线程在持有自身 `Arc<Mutex<Vcpu>>` 锁 (`cloud-hypervisor/vmm/src/cpu.rs:1438`) 的状态下**直接在 vCPU 线程内同步执行**!
   - `Bus::read`/`write` 先拿 `RwLock<BTreeMap<BusRange, Weak<dyn BusDeviceSync>>>` 读锁升级出目标设备的 `Arc<dyn BusDeviceSync>` (`Arc<Mutex<Dev>>`) 并立即释放 `RwLock`, 再争抢该设备的 `Mutex<Dev>`. 若 `SIGRTMIN` 在设备 `Mutex` 临界区内到达, 用户态 `handle_signal` 空转返回, vCPU 继续执行完 `BusDevice::read/write` (及可选的 `barrier.wait()`), 从 `KvmVcpu::run()` 返回后在下一轮循环顶部看到 `vcpus_pause_signalled == true`, 再执行上述 `immediate_exit = 1` 的 `KVM_RUN` 收敛步.

3. **Virtio 设备 Worker 在 `pause()` 时保持存活, 仅在 `reset()` / `shutdown()` 时退出线程**:
   - **`pause()` 停靠机制 (`PauseCommon`, `cloud-hypervisor/virtio-devices/src/thread_helper.rs:20-121`, `cloud-hypervisor/virtio-devices/src/epoll_helper.rs:166-215`)**: 每个设备通过 `VirtioCommon` 持有 `Arc<PauseCommon>` (`Mutex<PauseState { pause_requested, active_threads }>` + `Condvar` + `pause_evt: EventFd`). `PauseCommon::pause()` 置 `pause_requested = true`, 向 `pause_evt` 写 `1` 唤醒所有 Worker 的 `epoll::wait` (`EPOLL_HELPER_EVENT_PAUSE`), 并在 `Condvar` 上阻塞直到 `active_threads == 0`. Worker 线程收到 `EPOLL_HELPER_EVENT_PAUSE` 后调 `wait_if_paused()`, 将 `active_threads -= 1` 并睡在 `Condvar` 上 - **线程本身保持存活**, `Queue`、`io_uring` 实例与线程级 seccomp 均原地保留.
   - **`virtio-block` 的两阶段排空 (`cloud-hypervisor/virtio-devices/src/block.rs:264-266, 972-998, 1343-1365`)**: `Block::pause()` 不能直接停掉 Worker, 因为在途 `io_uring`/AIO 完成事件必须靠 Worker 线程收割! 因此它先置 `draining_active_requests = true` (阻止 Worker 从 virtqueue 取新请求), 保持 Worker 运行并轮询 `active_request_count == 0` (超时 30s `BLOCK_PAUSE_DRAIN_TIMEOUT`), 排空后调 `self.disk_image.sync_metadata()` 刷盘格式元数据 (如 QCOW2 L1/L2/refcount), 最后才调 `self.common.pause()` 把 Worker 停靠到 `Condvar` 上.
   - **`resume()` 唤醒与防活锁 (`cloud-hypervisor/virtio-devices/src/device.rs:468-493`)**: `pause_common.resume()` 置 `pause_requested = false` 并 `notify_all()`, 随后**主动向所有已激活队列的 `queue_evt` 写 `1` 并向 guest 注入队列中断**, 防止快照恢复或暂停边界漏掉通知导致驱动与 Worker 互相等待.
   - **`reset()` / `shutdown()` 销毁线程 (`WorkerThreads`, `cloud-hypervisor/virtio-devices/src/device.rs:220-260, 362-369, 419-421`)**: 将 `VirtioCommon.workers` 置 `None`, 触发 `Drop for WorkerThreads`: 先向共享 `kill_evt` 写 `1`, **同时调 `pause_common.resume()`** (确保睡在 `Condvar` 上的已暂停 Worker 能醒来回到 `epoll::wait` 消费 `EPOLL_HELPER_EVENT_KILL` 退出!), 然后逐个 `join()` 回收线程.

### 2.3 已核实的死锁隐患、锁序复杂度与状态撕裂缺陷

1. **缺陷 A - `VirtioPciDevice` 激活 `Barrier::new(2)` 与 `Vm::pause` / `Vm::shutdown` 竞态导致超时和 `VmState` 撕裂**:
   - 当 guest 向 virtio-pci 写 `DRIVER_OK` 时, vCPU 线程在 `VirtioPciDevice::write_bar` (`cloud-hypervisor/virtio-devices/src/transport/pci_device.rs:1333-1344`) 中创建 `Barrier::new(2)`, 将 activator 推入 `pending_activations`, 写 `activate_evt` 通知 VMM 主循环, 随后在 `VmOpsHandler::mmio_write` (`cloud-hypervisor/vmm/src/vm.rs:417-421`) **阻塞于 `barrier.wait()`**; 另一端必须由 VMM 线程执行 `VirtioPciDeviceActivator::activate()` (`cloud-hypervisor/virtio-devices/src/transport/pci_device.rs:349-353`) 才能放行.
   - `Vm::pause()` 虽然在 `cloud-hypervisor/vmm/src/vm.rs:2897` 预先调了一次 `self.activate_virtio_devices()`, 但在第 2899 行返回后到第 2901 行 `cpu_manager.pause()` 踢停所有 vCPU 之间的窗口内, 任一仍在运行的 vCPU 只要写 `DRIVER_OK`, 就会阻塞在 `barrier.wait()`, 而唯一能消费 `activate_evt` 的 VMM 线程此时正阻塞在 `CpuManager::pause() -> signal_vcpus() -> wait_until_signal_acknowledged()` 中!
   - **严重后果 1 (状态撕裂永久卡死)**: 1000ms 后 `wait_until_signal_acknowledged()` 超时报 `SignalAcknowledgeTimeout`, `CpuManager::pause()` 在 `cloud-hypervisor/vmm/src/cpu.rs:2784-2788` 直接 `?` 返回 `Err`, **没有回滚第 2784 行已设为 `true` 的 `vcpus_pause_signalled`**! 结果 `Vm::pause()` 失败退出, `Vm.state` 仍停留在 `VmState::Running`, 但其余所有 vCPU (以及随后被 `EpollDispatch::ActivateVirtioDevices` 放行的那个 vCPU) 看到 `vcpus_pause_signalled == true` 后**全部进入 `thread::park()` 永久挂起**, 而用户调 `vm.resume` 又会被 `Running.valid_transition(Running)` 拒绝!
   - **严重后果 2 (停机直接 `exit(1)`)**: 若上述竞态发生在 `Vm::shutdown()` (`cloud-hypervisor/vmm/src/vm.rs:2030-2036`), `cpu_manager.shutdown()` 同样卡在 `signal_vcpus()` 1000ms 超时, `Vm::shutdown()` 直接打印 `FATAL: Failed stopping vCPUs during shutdown` 并调 **`exit(1)`**, 跳过一切磁盘元数据刷盘与 socket 清理!
   - 这也是为何 CH 在引入异步 `MigrationWorker` 时不得不给 `VmOwnership::Migration` 塞入 `Weak<Mutex<DeviceManager>>` (`cloud-hypervisor/vmm/src/lib.rs:692, 2351-2363`), 让 VMM 线程在迁移线程调 `vm.pause()` 期间仍能代为响应 `ActivateVirtioDevices`.

2. **缺陷 B - `AcpiShutdownDevice` / `I8042Device` / `Cmos` 的 `while !vcpus_kill_signalled` 自旋等待与 `Vm::pause` 及迁移死锁**:
   - Guest 写 `0x600` (ACPI S5 关机或 ACPI Reset)、`0x64` (`0xfe` i8042 Reset) 或 `0x71` (`0x8f` CMOS Reset) 时, vCPU 线程在 `BusDevice::write` 内写完 `guest_exit_evt` / `reset_evt` 后, **在持有设备 `Mutex` 和 `Vcpu` `Mutex` 的状态下进入死循环 `while !self.vcpus_kill_signalled.load(Ordering::SeqCst) { thread::sleep(1ms); }`** (`cloud-hypervisor/devices/src/acpi.rs:89-93, 106-110`, `cloud-hypervisor/devices/src/legacy/i8042.rs:54-58`, `cloud-hypervisor/devices/src/legacy/cmos.rs:118-122`).
   - 若此时 VMM 线程正在执行 `vm.pause`, VMM 线程等 vCPU 置 `vcpu_run_interrupted = true`, 而该 vCPU 等 VMM 线程调 `CpuManager::shutdown()` 置 `vcpus_kill_signalled = true`, 形成环路等待直至 1s 超时撕裂状态!
   - 若此时处于 `VmOwnership::Migration` (precopy 阶段), VMM 线程收到 `Reset` / `GuestExit` 后调 `vm_reboot()` / `vmm_shutdown()` 会直接报错 `Err(VmMigrating)` 并退出 `control_loop` (`cloud-hypervisor/vmm/src/lib.rs:2315-2341`), **`vcpus_kill_signalled` 永远不会被置 `true`**, 该 vCPU 一直死循环直到 `main` 在 `MigrationWorkerHandle::drop` 中阻塞等待 `MigrationWorker` 在 `vm.pause()` 处撞上 1s 超时失败并最终 `Drop for Vm`!

3. **缺陷 C - 多段拆分 I/O 在 `immediate_exit` 收敛步中的隐患 (`cloud-hypervisor/vmm/src/cpu.rs:1399-1405`)**:
   - CH 只对 `immediate_exit = true` 执行**单次** `lock.run()` 并断言返回值匹配 `Ok(VmExit::Ignore)`.
   - 若上一条指令是跨页拆分 MMIO 或 `REP INS/OUTS`, 内核 `complete_userspace_io` 推进当前段后可能直接发起下一段 `KVM_EXIT_MMIO` / `KVM_EXIT_IO` (早于 `immediate_exit` 检查): `KvmVcpu::run()` 会在内部再次调 `vm_ops.mmio_write` 并返回 `Ok(VmExit::Ignore)`, 此时**新一段的 `complete_userspace_io` 尚未回写内核**, vCPU 就带着半条未完成指令停靠进 `Paused` 并可被 `snapshot()` 导出!
   - 更糟的是, 若该次 `lock.run()` 返回非 `Ignore` (如 `VmExit::IoapicEoi`、`VmExit::Debug`、`VmExit::Reset`), 第 1402-1403 行直接 `break` 退出 vCPU 线程循环, **既不设 `vcpu_run_interrupted = true` 也不设 `vcpu_paused = true`**, 导致 `CpuManager::pause()` 在第 2794 行 `while !state.paused.load(SeqCst)` 处**无限期死锁**!

4. **锁序地雷 (`Arc<Mutex<...>>` 网状共享)**:
   - `CpuManager::vcpu_states` 被 VMM 线程与 `AcpiCpuHotplugController` MMIO 设备共享: CH 曾在此发生真实死锁, 不得不在 `signal_vcpus()` 留下警告注释 (`cloud-hypervisor/vmm/src/cpu.rs:1724-1735`), 严禁跨 `wait_until_signal_acknowledged` 持有 `vcpu_states` 锁.
   - `VmConfig` 锁与 `DeviceManager` 锁存在反向获取风险: VMM `Vm::resize` 先读配置再通知 `DeviceManager`, 而 vCPU 执行 PCI eject MMIO 时先持 `DeviceManager` 锁再改 `VmConfig`, 迫使 `cloud-hypervisor/vmm/src/vm.rs:2081-2084` 手工提前释放 `config` 锁.

---

## 3. Q3: 时钟、定时器与 `pause` vs `snapshot` 的 KVM 状态提取

### 3.1 状态提取时机: `Vm::pause` 仅抓时钟, `Vm::snapshot` 才按需全量提取

- **`Vm::pause()` 不提取任何 vCPU 寄存器、LAPIC 或设备状态**: 在 `cloud-hypervisor/vmm/src/vm.rs:2901-2906`, `Vm::pause()` 仅在 vCPU 全部停靠后调用 `self.saved_clock = self.capture_guest_clock()?` (`cloud-hypervisor/vmm/src/vm.rs:2847-2861`), 捕获 `SavedClock { mode: ClockRestoreMode::SameHostResume, state: ClockState }`.
- **全量状态仅在 `Vm::snapshot()` 运行时提取 (`cloud-hypervisor/vmm/src/vm.rs:2966-3013`)**:
  - `VmSnapshot` 直接复用 `pause()` 时已保存在 `self.saved_clock` 中的 `ClockState` (`cloud-hypervisor/vmm/src/vm.rs:2988`), 避免 `pause` 到 `snapshot` 之间的宿主挂钟流逝污染快照基准时间!
  - `CpuManager::snapshot()` (`cloud-hypervisor/vmm/src/cpu.rs:2850-2878`) 使用 `thread::scope` (`parallel_map`, 最多 32 线程, `cloud-hypervisor/vmm/src/cpu.rs:127-128, 741-770`) 并行对每个 `KvmVcpu` 调用 `vcpu.state()`.
  - **KVM `GET` / `SET` ioctl 隐式副作用与严格顺序** (`cloud-hypervisor/hypervisor/src/kvm/mod.rs:2817-2958, 3084-3196`):
    - **提取序 (`KvmVcpu::state`)**: `KVM_GET_CPUID2` -> **`KVM_GET_MP_STATE`** (必须最先! 因为内核 `kvm_apic_accept_events()` 会修改 vCPU 与 LAPIC 内部状态) -> `KVM_GET_REGS` -> `KVM_GET_SREGS` -> `KVM_GET_XSAVE2` -> `KVM_GET_XCRS` -> **`KVM_GET_LAPIC`** (也会刷新内核 LAPIC 状态) -> `KVM_GET_FPU` -> `KVM_GET_NESTED_STATE` -> `KVM_GET_MSRS` -> **`KVM_GET_VCPU_EVENTS`** (必须放在上述可能改状态的 `GET` 之后!) -> `KVM_GET_TSC_KHZ` -> `KVM_GET_ONE_REG(KVM_REG_GUEST_SSP)` (保存用户态 CET shadow stack pointer).
    - **恢复序 (`KvmVcpu::set_state`)**: `CPUID2` -> `MP_STATE` -> `REGS` (会无条件清空待注入异常, 必须早于 `VCPU_EVENTS`) -> `SREGS` (恢复 `APIC_BASE`, 必须早于 `LAPIC`) -> `XSAVE2`/`XCRS` -> `LAPIC` (必须早于 `MSRS`, 否则 `MSR_IA32_TSC_DEADLINE` 恢复失败!) -> `FPU` -> `TSC_KHZ` -> `HYPERV_SYNIC` -> `MSRS` -> `NESTED_STATE` -> `GUEST_SSP` -> `VCPU_EVENTS` (压轴恢复 pending exceptions/interrupts).

### 3.2 `kvmclock`、`KVM_KVMCLOCK_CTRL`、TSC、LAPIC 与 PIT2/IRQChip 的连续性处理

| 组件 / 机制 | `pause -> resume` (`SameHostResume`) | `snapshot -> restore -> resume` (`SnapshotRestore`) | 精确源码位置 |
| :--- | :--- | :--- | :--- |
| **`KVM_GET_CLOCK` 捕获** | `KvmVm::snapshot_clock` 调 `get_clock()?.with_realtime_filled()` (若内核未填 `KVM_CLOCK_REALTIME`, 用宿主 `SystemTime::now()` 补填并置位 `KVM_CLOCK_REALTIME`) + 读 vCPU0 `MSR_IA32_TSC` | 复用 `pause` 时刻捕获并序列化进 `VmSnapshot` 的同一份 `ClockState { data, tsc }` | `cloud-hypervisor/hypervisor/src/kvm/mod.rs:1142-1155`, `cloud-hypervisor/hypervisor/src/lib.rs:193-240` |
| **`KVM_SET_CLOCK` 恢复** | `KvmVm::restore_clock` 直接调 `set_clock(&state.data)` (**保留 `KVM_CLOCK_REALTIME` 标志**, 让内核将 `pause` 期间流逝的宿主墙钟加到 `kvmclock` 上, 与宿主未停表的物理 TSC 保持对齐!) | `Preserve` 模式: 剥除 `KVM_CLOCK_REALTIME` 后调 `KVM_SET_CLOCK`, 冻结在快照时刻; `Advance` 模式 (默认): 带 `KVM_CLOCK_REALTIME` 调 `KVM_SET_CLOCK` 推进挂钟差值 | `cloud-hypervisor/hypervisor/src/kvm/mod.rs:1179-1196`, `cloud-hypervisor/hypervisor/src/lib.rs:262-291` |
| **TSC 与 `TSC_OFFSET`** | 同机物理 TSC 在暂停期自然递增, 不改 `KVM_VCPU_TSC_OFFSET` | 1. `create_vcpus` 并行恢复各核 MSR 后调 `synchronize_tsc_offsets`: 读 vCPU0 的 `KVM_VCPU_TSC_CTRL` / `KVM_VCPU_TSC_OFFSET` 统一写入所有 vCPU, 消除多线程恢复时间差以激活 KVM masterclock; 2. `Advance` 模式 `resume` 时计算 `ticks = (new_clock - saved_clock) * khz / 1e6`, 若 `delta > 0` 则统一推进所有 vCPU 的 `KVM_VCPU_TSC_OFFSET` | `cloud-hypervisor/vmm/src/cpu.rs:1169-1197`, `cloud-hypervisor/hypervisor/src/kvm/mod.rs:1197-1224, 3344-3370` |
| **`TSC_DEADLINE` & LAPIC** | 内核态 LAPIC 保持原状 | `set_state` 先恢复 `LapicState` 再写 `MSR_IA32_TSC_DEADLINE`; `Advance` 模式推进 TSC offset 后, `restore_clock` 再次重读并重设非零 `MSR_IA32_TSC_DEADLINE` 以促使内核按新 TSC 重装 LAPIC timer | `cloud-hypervisor/hypervisor/src/kvm/mod.rs:1225-1245, 3132-3150` |
| **`KVM_KVMCLOCK_CTRL`** | `CpuManager::resume()` 对每个 vCPU 无条件调 `fd.kvmclock_ctrl()` (忽略未初始化时的 `-EINVAL`), 防 Linux pvclock / Windows Hyper-V TSC 页 soft-lockup | 因放在 `CpuManager::resume()` 中, 冷恢复/热迁移首次 `resume` 时同样自动生效 | `cloud-hypervisor/vmm/src/cpu.rs:2805-2816`, `cloud-hypervisor/hypervisor/src/kvm/mod.rs:2503-2514` |
| **IRQChip & PIT2** | **不使用内核 IOAPIC/PIC, 不创建 `KVM_CREATE_PIT2`**! 强制要求 `KVM_CAP_SPLIT_IRQCHIP` (仅内核 LAPIC + 用户态 `devices/src/ioapic.rs`, `0x61` 端口静态返回 `0x20`), 从架构上彻底消除了 `PIT2` 与 `KVM_GET_IRQCHIP` 竞态 | 用户态 IOAPIC 作为 `DeviceTree` 节点随 `DeviceManager::snapshot()` 序列化恢复 | `cloud-hypervisor/hypervisor/src/kvm/mod.rs:1084-1097`, `cloud-hypervisor/hypervisor/src/kvm/x86_64/mod.rs:61`, `cloud-hypervisor/devices/src/legacy/i8042.rs:40-43` |
| **`virtio-watchdog`** | `pause()` 调 `timerfd_setup(0)` 撤除宿主 `CLOCK_MONOTONIC` 定时器; `resume()` 将 `last_ping_time` 重置为 `Instant::now()` 并重装定时器 | `Watchdog::new` 恢复 `state.enabled` 时同样重置 `last_ping_time = Some(Instant::now())`, 避免离线时长误触发复位 | `cloud-hypervisor/virtio-devices/src/watchdog.rs:225-227, 418-443` |

---

## 4. Q4, Q5 & Q6: 并发操作、`VmOwnership` 迁移/热升级移交、停机、`Drop` 审计与 `Reset`

### 4.1 `VmOwnership` 与 `send_migration` (含本地 `MemFDs` 热升级) 提交点协议

1. **排他所有权转移 (`VmOwnership`, `cloud-hypervisor/vmm/src/lib.rs:681-717, 3403-3576`, `cloud-hypervisor/vmm/src/migration/worker.rs:1-209`)**:
   - `vm.send-migration` 校验前置条件 (`!vm.restoring()`, `state` 为 `Running` 或 `Paused`, 若 `MigrationMode::MemFDs` 则要求 UNIX socket + shared/hugepages 内存) 后, 拍下 `vm_info_snapshot`, 预编译 3 个迁移线程的 seccomp BPF 程序, 然后调 `self.vm.take_owned_or(...)` **将 `Vm` 按值搬出 `Vmm`**.
   - `MigrationWorker::spawn` 先创建 `"migration-worker"` 线程, 再通过零容量同步通道 `mpsc::sync_channel(0)` 将 `Vm` 移交给子线程: 若 `thread::spawn` 失败, `Vm` 在 `MigrationWorkerSpawnError.vm` 中原样退回并恢复 `self.vm = VmOwnership::Owned(e.vm)` (`cloud-hypervisor/vmm/src/migration/worker.rs:153-186, 3552-3555`), 保证 spawn 失败绝不丢失 `Vm`!
   - 迁移进行期间 `self.vm` 处于 `VmOwnership::Migration`, 除 `vm.info` (读静态快照)、`vmm.ping`、`vm.cancel-migration` (置 `cancel_migration: AtomicBool`) 和 `EpollDispatch::ActivateVirtioDevices` (经 `Weak<Mutex<DeviceManager>>`) 外, 所有其他 API 均被 `VmOwnership::Migration` 分支拦截并返回 `VmError::VmMigrating` (`409 Conflict`).

2. **`send_migration` 完整时序与提交点 (`cloud-hypervisor/vmm/src/lib.rs:1739-1978`)**:
   - 建立连接并握手 `Request::start()`; 若为本地热升级 `MigrationMode::MemFDs`, 通过 `UnixStream::send_with_fd` (`SCM_RIGHTS`) 发送所有内存槽 fd (`vm.send_memory_fds`, `cloud-hypervisor/vmm/src/vm.rs:2640-2666`), 再发 `VmMigrationConfig`.
   - 若 `!preserve_source`, 调 `vm.notify_started_migration()?`: `Block` 调 `sync_metadata()`, `Net` 停 GARP, `VhostUserCommon` 置 `migration_started = true`.
   - 内存传输与暂停: `Precopy` 执行多轮脏页迭代 (收敛条件: 剩余 0 字节、预估停机 `<= downtime_ms`、或达到 `timeout_s` 且策略为 `TimeoutStrategy::Ignore`, `cloud-hypervisor/vmm/src/lib.rs:1617-1675`), 然后 `vm.pause()` 并传最后一轮脏页; `MemFDs` (热升级) 与 `Postcopy` 直接 `vm.pause()`.
   - **释放磁盘锁前的最后取消点 (`cloud-hypervisor/vmm/src/lib.rs:1858-1870`)**: 检查 `cancel_migration.load(Acquire)`; 通过后若 `!preserve_source`, 调 **`vm.release_disk_locks()?`** (`fcntl::clear_lock`) 提前释放所有磁盘文件的建议锁, 以便目标端在收到 `Command::State` 执行 `vm.restore()` 时能成功 `try_lock_disks()` (`cloud-hypervisor/vmm/src/vm.rs:2581-2585`).
   - 调 `vm.snapshot()?` (其中 `VhostUserCommon::snapshot` 在 `migration_started` 下会直接 `libc::shutdown(SHUT_RDWR)` 断开后端连接并视配置 `remove_file` 删 socket, `cloud-hypervisor/virtio-devices/src/vhost_user/mod.rs:908-935`; `Precopy` 再补发一次 snapshot 副作用产生的脏页), 发送 `Command::State`.
   - **提交点 (`cloud-hypervisor/vmm/src/lib.rs:1923-1944`)**: 将 socket 读超时设为无限 (`set_read_timeout(None)`, 见注释 `#9208`), **置 `*vm_moved_to_destination = true`**, 发送 `Request::complete()` (若原态为 `Running`, 目标端收到后立即 `vm.resume()`, `cloud-hypervisor/vmm/src/lib.rs:1139-1160`) 或 `Request::complete_paused()`.
   - 提交后收尾 (`cloud-hypervisor/vmm/src/lib.rs:1958-1977, 2176-2265`): 停 dirty log, `Postcopy` 等待缺页服务线程排空全部页面, 若 `!preserve_source` 调 `vm.notify_completed_migration()` (杀死 vhost-user 线程并置 `vu = None` 防重连/重复删 socket). Worker 写 `check_migration_evt` 通知 VMM 线程; `Vmm::check_migration()` `join()` 回收结果:
     - 若成功且 `preserve_source == true` (仅 `MemFDs` 允许): 将 `Paused` 的 `Vm` 放回 `self.vm = VmOwnership::Owned(vm)`;
     - 若成功且 `!preserve_source`: 置 `self.vm = VmOwnership::None`, 调 **`vm.shutdown()`**, 向 `self.exit_evt` 写 `1` 触发源 VMM 进程退出, 并在作用域末尾 **`Drop` `vm`**;
     - 若提交前取消或失败 (或非 Postcopy 下 `Complete` 失败): 调 `try_resume_vm_after_failed_migration(vm)` -> `vm.notify_failed_migration()` -> 若 `initial_vm_state == Running` 且当前 `Paused` 则 `vm.resume()` (若 `resume` 失败则写 `exit_evt` 退出进程) -> `vm.stop_dirty_log()` -> 归还 `self.vm = VmOwnership::Owned(vm)`.

3. **CH 在所有权移交与回滚上的三大严重 Bug (对本项目的核心警示)**:
   - **Bug 1 - 源 VMM 提交移交后析构 `QcowMetadata` 越权篡改共享磁盘并清零 `DIRTY` 位**: `virtio-devices::Block` **没有实现 `notify_completed_migration()`**! 源端在第 1867 行早已释放磁盘 `fcntl` 锁, 目标端收到 `Complete` 后已在运行并写入共享 QCOW2 镜像 (磁盘头 `IncompatFeatures::DIRTY = 1`). 随后源端 `check_migration()` 丢弃 `vm`, 触发 `Drop for QcowMetadata -> QcowMetadata::shutdown()` (`cloud-hypervisor/block/src/formats/qcow/metadata.rs:416-430, 568-572` 及 `cloud-hypervisor/block/src/formats/qcow/header.rs:710-721`): **在无锁状态下对共享文件执行 `sync_all()` 并向偏移 72 处覆写源端陈旧的 `incompatible_features` 将 `DIRTY` 位清零 + `fsync()`**! 一旦目标端后续崩溃, 共享 QCOW2 镜像因 `DIRTY == 0` 被误判为干净关闭而跳过修复, 且若目标端期间置位了 `CORRUPT` 也会被源端抹掉!
   - **Bug 2 - `release_disk_locks()` 与提交点之间失败回滚后未重新加锁**: 在第 1867 行 `vm.release_disk_locks()` 之后到第 1938 行发送 `Complete` 之前, 若 `open_fault_connection`、`vm.snapshot()` 或 `send_state()` 失败, `try_resume_vm_after_failed_migration` (`cloud-hypervisor/vmm/src/lib.rs:2193-2226`) 直接 `vm.resume()` 恢复源 VM 运行, **完全忘记重新调用 `vm.device_manager().lock().unwrap().try_lock_disks()`**, 导致源 VM 在未持任何磁盘锁的裸奔状态下继续写盘!
   - **Bug 3 - 迁移期间的 `Exit` (`SIGTERM`)、`Reset`、`GuestExit` 抢占合流完全缺失**: `Vmm::control_loop` 在 `cloud-hypervisor/vmm/src/lib.rs:2306, 2315, 2332` 留下了三处 `// TODO: Future follow-up must resolve lifecycle handling while migrating`. 迁移期间收到 `SIGTERM` 触发 `EpollDispatch::Exit -> self.vmm_shutdown()` 会直接返回 `Err(Error::VmmShutdown(VmError::VmMigrating))`, 不仅**没有置 `cancel_migration = true`**, 反而让 `control_loop` 异常返回 `Err`, 主线程在析构 `Vmm` 时卡进 `MigrationWorkerHandle::drop` (`cloud-hypervisor/vmm/src/migration/worker.rs:68-75`) 傻等迁移线程跑完并以退出码 `1` 报错退出!

### 4.2 Guest 关机、硬复位 (`Reset`)、`power_button`、运行期错误与退出事实汇聚

1. **触发源与策略配置 (`--guest-shutdown-action` / `--guest-reset-action`)**:
   - **Guest Shutdown (`guest_exit_evt` -> `EpollDispatch::GuestExit`, `cloud-hypervisor/vmm/src/lib.rs:720-727, 2329-2342`)**: x86 `AcpiShutdownDevice` 收到 PIO `0x600` 写入 S5 值 `(5 << 2) | (1 << 5)` (`cloud-hypervisor/devices/src/acpi.rs:96-111`), 或 aarch64/riscv64 `KVM_SYSTEM_EVENT_SHUTDOWN` (`cloud-hypervisor/hypervisor/src/kvm/mod.rs:2349-2355`). 默认 `GuestShutdownAction::ExitVmm` 调 `vmm_shutdown()` 并退出进程 (退出码 `0`); `ShutdownVm` (原 `--no-shutdown`) 调 `vm_shutdown()` 保留 VMM 控制面存活.
   - **Guest Reset (`reset_evt` -> `EpollDispatch::Reset`, `cloud-hypervisor/vmm/src/lib.rs:730-739, 2311-2328`)**: 汇聚了 6 类触发源 - (a) x86 triple fault (`VcpuExit::Shutdown` 被映射为 `VmExit::Reset`, `cloud-hypervisor/hypervisor/src/kvm/mod.rs:2338-2341`), (b) 异常退回用户态的 `VcpuExit::Hlt` (`mod.rs:2343-2346`), (c) aarch64/riscv64 `KVM_SYSTEM_EVENT_RESET` (`mod.rs:2351-2352`), (d) ACPI `RESET_REG` 写 `1` 到 `0x600` (`devices/src/acpi.rs:82-94`), (e) i8042 写 `0xfe` 到 `0x64` (`devices/src/legacy/i8042.rs:47-59`), (f) CMOS 索引 `0x8f` 写 `0` 到 `0x71` (`devices/src/legacy/cmos.rs:113-123`), (g) `virtio-watchdog` 超时 (`virtio-devices/src/watchdog.rs:172-175`). 默认 `GuestResetAction::ResetVm` 调 `self.vm_reboot()`; 亦可配置为 `ExitVmm` 或 `ShutdownVm`.
   - **`vm.power-button` (`cloud-hypervisor/vmm/src/vm.rs:2710-2732`, `cloud-hypervisor/vmm/src/device_manager.rs:6053-6105`)**: 纯无状态脉冲 - x86 向 `AcpiGedDevice` 置位 `POWER_BUTTON_CHANGED` 并触发 GED SCI 中断 (aarch64 额外触发 PL061 GPIO key 3), 立即返回 `Ok(())`, **不修改 `VmState`, 也不设宿主优雅关机超时升级定时器**.
   - **`pvpanic` (`cloud-hypervisor/devices/src/pvpanic.rs:247-256`)**: 仅打日志并通过 `event_monitor` 广播 `"guest"/"panic"` 事件, 不暂停亦不终止 VM.

2. **`Vmm::vm_reboot` 的销毁重建模型 vs 设备级 `VirtioDevice::reset`**:
   - **整机复位 (`Vmm::vm_reboot`, `cloud-hypervisor/vmm/src/lib.rs:2721-2785`)**: **不是原地复位**! 它取出旧 `Vm`, 克隆 `Arc<Mutex<VmConfig>>` (运行期所有热插拔与内存/CPU resize 均已同步写回该 `VmConfig`, `cloud-hypervisor/vmm/src/vm.rs:2070, 2099-2108, 2186-2188`), 调 `vm.shutdown()` 并彻底析构旧 `Vm` (销毁 `KvmVm`、`KvmVcpu`、`MemoryManager` 匿名 RAM 映射、全部设备并释放磁盘锁; **唯一跨重启复用的只有 `Vmm` 持有的 `serial_socket_listener`、`console_socket_listener`、`serial_tcp_listener`、`console_tcp_listener`**, 以免在沙箱内重新 bind 失败, `cloud-hypervisor/vmm/src/console_devices.rs:97-100, 270-274, 323-327`), 然后重新调 `pre_create_console_devices`、`Vm::new` 与 `vm.boot()`.
   - **设备级复位 (`VirtioDevice::reset`) vs `virtio-mem`**: Guest 写 `0` 到 `device_status` 时触发 `VirtioPciDevice::write_bar` (`cloud-hypervisor/virtio-devices/src/transport/pci_device.rs:1348-1358`) 调 `device.reset()`. 在 `virtio-devices/src/mem.rs:1006-1009`, `Mem::reset()` 仅调 `self.common.reset()` 停止队列 Worker, **完全保留 `blocks_state`、`config.plugged_size` 与底层内存内容**, 符合 Virtio 规范; 而整机 `vm_reboot()` 因销毁重建整个 `MemoryManager` 才会清空内存并根据 `VmConfig.memory.hotplugged_size` 重新初始化.

3. **运行期故障隔离、退出码失真与并发事件覆盖 (`cloud-hypervisor/vmm/src/lib.rs:2295-2411`, `cloud-hypervisor/cloud-hypervisor/src/main.rs:1129-1143`)**:
   - **局部隔离**: Virtio Worker 返回 `Ok(Err(EpollHelperError))` (如坏描述符链) 时, `spawn_virtio_thread` (`cloud-hypervisor/virtio-devices/src/thread_helper.rs:160-166`) 调 `mark_device_needs_reset` 置位 `DEVICE_NEEDS_RESET` 并注入配置中断, 不杀 VM.
   - **致命故障退出码失真 (`ExitFacts` 缺失的反面教材)**: Virtio Worker panic (`thread_helper.rs:156-159`)、vCPU `KvmVcpu::run()` 返回 `Err` (`cpu.rs:1479-1484`)、vCPU 线程 panic (`cpu.rs:1496-1500`)、`http-server` / `event-monitor` / `serial-manager` panic, 与正常的 `SIGTERM` / `SIGINT` **共用同一个无载荷的 `exit_evt: EventFd`**! 一旦 vCPU 报错或 Worker panic 写了 `exit_evt`, `control_loop` 走 `EpollDispatch::Exit -> self.vmm_shutdown()` 返回 `Ok(())`, `main.rs:1129-1133` 竟然打印 `"Cloud Hypervisor exited successfully"` **并以退出码 `0` 退出**!
   - **并发触发器互相覆盖**: `epoll::wait` 同一批返回的多个事件按 `events[..num_events]` 顺序串行处理 (`lib.rs:2295`): 若 `Exit`、`GuestExit`、`Reset` 或 `Api` 同批就绪, 排在前面的直接 `break 'outer` 或执行 `vm_reboot()`, 排在后面的事件在退出路径上被静默丢弃, 无任何并半格聚合.

### 4.3 `Drop` 实现全量审计表

| 类型 | 源码位置 | `Drop` 隐式副作用 | 风险评估与借鉴 |
| :--- | :--- | :--- | :--- |
| `Vm` | `cloud-hypervisor/vmm/src/vm.rs:515-521` | `catch_unwind` 包裹调用 `self.shutdown()`: 停止并 `join` 所有 vCPU 与负载线程; 若 `shutdown()` 失败或 panic 直接 **`process::exit(1)`** | 若线程卡死超过 1s 信号确认超时, 析构直接强杀进程 |
| `CpuManager` | `cloud-hypervisor/vmm/src/cpu.rs:772` | **无 `Drop` 实现** (依赖 `Vm::shutdown` 调 `CpuManager::shutdown`) | 若 `Vm` 构造半途在 `DeviceManager::new` 失败, 此时尚未调 `start_boot_vcpus` 故无悬挂线程 |
| `DeviceManager` | `cloud-hypervisor/vmm/src/device_manager.rs:6682-6698` | 清空 `mmio_regions`; 对所有 `virtio_devices` 调 `shutdown()` (阻塞 `join` Worker); 若保存过 `original_termios_opt`, 对 `stdout` 调 `tcsetattr` 恢复终端模式 | 阻塞 `join` 全部设备线程 |
| `WorkerThreads` | `cloud-hypervisor/virtio-devices/src/device.rs:251-260` | 写 `kill_evt` + `pause_common.resume()`, 循环阻塞 `join()` 所有 virtio Worker | 若某个同步阻塞 I/O Worker 卡在内核不可中断睡眠, `Drop` 永久挂死 |
| `QcowMetadata` | `cloud-hypervisor/block/src/formats/qcow/metadata.rs:416-430, 568-572` | **调 `sync_caches()` (`sync_all()`) 并对可写文件清零 QCOW2 `DIRTY` 位 + `fsync()`** | **灾难性副作用**: 热迁移移交所有权后在源端 `Drop` 中无锁改写目标端正在写的共享磁盘头! |
| `UringDataIo` | `cloud-hypervisor/block/src/io/async_io/uring_data_io.rs:260-306` | 重试提交残留 SQE, 循环 `submit_and_wait(1)` 排空在途 CQE (最多 `2 * in_flight.len()` 次); **若仍排不空则调 `mem::forget(mem::take(&mut self.in_flight))` 故意泄漏缓冲区** | **极佳的内存安全实践**: 宁可泄漏弹跳缓冲区也绝不在内核 `io_uring` 仍在 DMA 时释放内存 (直接对应本项目不变量 L4!) |
| `vhost_user::{Blk,Net,Fs,Generic}` | `cloud-hypervisor/virtio-devices/src/vhost_user/blk.rs:234-238`, `cloud-hypervisor/virtio-devices/src/vhost_user/mod.rs:787-804` | `join` Worker 线程关闭连接; 若 `unlink_socket == true` 则调 **`remove_file(&self.socket_path)`** | 迁移成功靠 `notify_completed_migration` 提前将 `self.vu = None` 才避免误删 socket |
| `MemoryManager` & `GuestRegion` | `cloud-hypervisor/vmm/src/memory_manager.rs:3839-3845`, `cloud-hypervisor/vm-allocator/src/guest_memory.rs:388-435` | `MemoryManager` 停 UFFD 线程; `GuestRegion` 调 `KVM_SET_USER_MEMORY_REGION2(size=0)` 解绑 memslot (失败直接 **`process::exit(1)`**) 和 `madvise(MADV_UNMERGEABLE)`, 随后 `MmapRegion` 执行 `munmap` | 靠字段析构序及 `Arc` 引用计数使 `GuestRegion` 晚于 `Vcpu`/`WorkerThreads` 释放, 无显式编译期 `AllExited` 令牌 |
| `VfioPciDevice` & `InterruptRoute` | `cloud-hypervisor/pci/src/vfio.rs:2998-3018`, `cloud-hypervisor/vmm/src/interrupt.rs:152-164` | VFIO 解映射 DMA MMIO 并关闭硬件 MSI-X/MSI/INTx; `InterruptRoute` 归还 GSI | 操作真实宿主硬件态 |
| `SerialManager` / `EventMonitorThread` / `MigrationWorkerHandle` | `cloud-hypervisor/vmm/src/serial_manager.rs:485-492`, `cloud-hypervisor/vmm/src/lib.rs:412-419`, `cloud-hypervisor/vmm/src/migration/worker.rs:68-75` | 发停止消息/eventfd 并阻塞 `join()` 后台线程 | `MigrationWorkerHandle::drop` 在未通知取消时直接 `join()` 会拖慢异常退出 |
| `LockedUnixListener` & `SocketLock` | `cloud-hypervisor/vmm/src/locked_unix_listener.rs:75-79, 137-143` | 按字段声明序: 先在仍持有 `<path>.lock` 排他写锁时 `remove_file(<path>)`, 再析构 `_lock` 删除 `<path>.lock` 并由内核释放文件锁 | **优秀设计**: 用伴生 `.lock` 文件锁门控 socket `unlink`, 彻底杜绝误删新实例接管的同名 socket |

---

## 5. Q7 & Q8: 构建/恢复流水线、信号处理、UDS 关机应答刷空与 Seccomp 时机

### 5.1 冷启动 (`Vm::new` + `Vm::boot`) 与冷/热恢复 (`Vm::new` + `Vm::restore`) 流水线

1. **阶段一: `Vm::new` -> `Vm::new_from_memory_manager` (`cloud-hypervisor/vmm/src/vm.rs:542-680, 808-917, 1024-1056, 1302-1439`)**:
   - **Step 1 (`create_hypervisor_vm`)**: `check_required_extensions()` -> `KVM_CREATE_VM` -> x86 设置 `KVM_SET_IDENTITY_MAP_ADDR`、`KVM_SET_TSS_ADDR` 并**在创建任何 memslot 和 vCPU 之前启用 `KVM_CAP_SPLIT_IRQCHIP`** (`cloud-hypervisor/vmm/src/vm.rs:1429-1436`). 若 `max_apic_id > 254` 则启用 `KVM_CAP_X2APIC_API` (`cloud-hypervisor/vmm/src/vm.rs:1351-1353`).
   - **Step 2 (`MemoryManager`)**: 冷启动调 `MemoryManager::new`, 快照恢复调 `MemoryManager::new_from_snapshot` (支持 `Copy`、`CopyOnWrite` `FICLONERANGE`/私有映射、或 UFFD 按需恢复; 热迁移接收端则复用已收到的 `existing_memory_files`), 完成初始 guest RAM 映射与 KVM memslot 注册 (`cloud-hypervisor/vmm/src/vm.rs:1367-1394`).
   - **Step 3 (`CpuManager::new` & `DeviceManager::new`)**: 校验配置、构建 NUMA 节点、`Bus`、公共 CPUID 模板及地址分配器, 启动限速器线程 (`cloud-hypervisor/vmm/src/vm.rs:562-631`).
   - **Step 4 (`hypervisor_specific_init`, KVM x86 常规路径)**:
     1. `memory_manager.allocate_address_space()` (`cloud-hypervisor/vmm/src/vm.rs:872-876`);
     2. 若为冷启动 (`snapshot.is_none()`), `load_payload_async()` 派生后台线程 `"payload_loader"` 异步将 ELF PVH / bzImage 内核与 cmdline 写入 guest RAM (`cloud-hypervisor/vmm/src/vm.rs:879-890, 1755-1787`);
     3. `cpu_manager.create_boot_vcpus(snapshot)`: 调用 `KVM_CREATE_VCPU` 创建所有 vCPU; 若 `snapshot.is_some()`, 并行调 `vcpu.restore()` 写回全量寄存器/LAPIC/MSR/VcpuEvents 并调 `synchronize_tsc_offsets` 对齐多核 TSC offset (`cloud-hypervisor/vmm/src/vm.rs:893-897`, `cloud-hypervisor/vmm/src/cpu.rs:1153-1173`);
     4. `init_kvm`: 创建中断控制器 (`DeviceManager::create_interrupt_controller`, x86 为用户态 IOAPIC, aarch64 为内核 VGIC, 必须在 vCPU 创建之后以恢复 GIC 状态) -> `vm.init()` -> `DeviceManager::create_devices()` (挂载 legacy/ACPI/串口/virtio/PCI/VFIO 设备, 快照模式下恢复各设备状态并准备激活器) (`cloud-hypervisor/vmm/src/vm.rs:901-910, 1024-1056`);
     5. 创建可选 `fw_cfg`、打开 `initramfs` 文件句柄, 将初始状态置为 `VmState::Created` (冷启动) 或 `VmState::Paused` (快照/迁移恢复) (`cloud-hypervisor/vmm/src/vm.rs:649-663, 914`).

2. **阶段二分支 A - 冷启动 `Vm::boot()` (`cloud-hypervisor/vmm/src/vm.rs:2445-2565`)**:
   - `try_lock_disks()` 获取所有磁盘镜像 `fcntl` 建议锁 -> `populate_fw_cfg()` -> x86 先行构建 ACPI 表与 `payload_loader` 线程并行 -> `entry_point()` `join` 内核加载线程 -> 逐核调 `configure_vcpu` (设置 CPUID、MSR、FPU、LAPIC LINT0/1、初始段寄存器与 PVH/bzImage 入口寄存器) -> `configure_system` (加载 initramfs、写入 PVH boot info / zero page / E820 / RSDP / SMBIOS) -> `start_boot_vcpus` (创建容量为 `boot_vcpus + 1` 的启动 `Barrier`, 派生全部 vCPU 线程就绪后一齐放行进入 `KVM_RUN`, `cloud-hypervisor/vmm/src/cpu.rs:1526-1565`) -> 置 `self.state = VmState::Running` (或 `BreakPoint`).

3. **阶段二分支 B - 恢复 `Vm::restore()` (`cloud-hypervisor/vmm/src/vm.rs:2567-2607`)**:
   - 将 `VmSnapshot.clock` 装入 `self.saved_clock` (`ClockRestoreMode::SnapshotRestore`) -> `try_lock_disks()` -> `populate_fw_cfg()` -> `regenerate_vmgenid()` (刷新 VMGenID 防随机数重放并置位 GED 通知) -> `start_restored_vcpus()` (预设 `vcpus_pause_signalled = true`, 派生所有活跃 vCPU 线程过启动 `Barrier` 后跑一次 `immediate_exit` 即全部停靠在 `thread::park()`, `cloud-hypervisor/vmm/src/cpu.rs:1641-1677`), 保持 `VmState::Paused`.

4. **半途失败清理缺口 (`cloud-hypervisor/vmm/src/lib.rs`)**:
   - **`vm_create` 回滚缺口 (`lib.rs:2490-2502`)**: 第 2490 行先执行了 `self.vm_config = Some(...)`, 第 2492 行 `pre_create_console_devices(self)?` 若因串口路径不存在或 socket 被占用而失败, **`self.vm_config` 不会回滚为 `None`**! 此后用户修正配置重发 `vm.create` 会永远报 `VmAlreadyCreated`, 必须先调 `vm.delete`.
   - **`vm_boot` 回滚缺口 (`lib.rs:2566-2568`)**: `let r = vm.boot(); self.vm = VmOwnership::Owned(vm); r` - 若 `Vm::new` 成功但 `vm.boot()` 失败 (例如 `try_lock_disks()` 锁冲突或内核缺少 PVH 头), **半成品的 `Vm` (处于 `VmState::Created`, 可能还持有部分已加锁的磁盘!) 仍被塞进 `self.vm = VmOwnership::Owned(vm)`**! 用户无法重调 `vm.boot` (报 `VmAlreadyCreated`), 只能调 `vm.shutdown` 或 `vm.delete` 销毁重来.
   - 相比之下, `vm_restore` (`lib.rs:2685-2691`) 和 `vm_receive_migration` (`lib.rs:3384-3395`) 在失败时显式调用了 `self.vm_delete()` 或 `vm.shutdown()` + `self.vm_config = None` 回滚.

### 5.2 信号处理、`vmm.shutdown` HTTP/UDS 响应刷空与按线程 Seccomp 安装时机

1. **信号处理拓扑 (`cloud-hypervisor/cloud-hypervisor/src/main.rs:125-138, 797-823`, `cloud-hypervisor/vmm/src/lib.rs:832-921`, `cloud-hypervisor/vmm/src/sigwinch_listener.rs:166-281`)**:
   - **单线程阶段预屏蔽**: `main` 在派生任何子线程前: (a) 若 `SeccompAction::Trap`, 注册零分配异步信号安全的 `SIGSYS` handler 向 stderr 打印违规 syscall 号与线程名后终止进程; (b) `signal(SIGCHLD, SIG_IGN)` 自动回收子进程; (c) 调 `block_signal` 屏蔽 `SIGWINCH`、`SIGTERM`、`SIGINT`, 确保后续所有线程默认继承该屏蔽掩码.
   - **专属信号线程 `"vmm_signal_handler"`**: 由 `Vmm::setup_signal_handler` 派生, 仅在该线程内 `unblock_signal` `SIGTERM` 与 `SIGINT`, 并通过 `signal_hook::iterator::Signals::forever()` 循环阻塞读取信号, 每次收到 `SIGTERM` 或 `SIGINT` 向 `exit_evt` 写 `1` (若写失败则恢复 `original_termios_opt` 并 `process::exit(1)`). 多次信号重复写 `exit_evt` 呈幂等唤醒, 无二次信号强杀升级逻辑 (因此在迁移期间 `vmm_shutdown` 报 `VmMigrating` 时反而一发即崩). `control_loop` 退出后调 `signals.close()` 并 `join` 该线程 (`cloud-hypervisor/vmm/src/lib.rs:2415-2422`).
   - **`SIGHUP` 与 `SIGPIPE` 缺口**: 生产代码完全未注册 `SIGHUP` (收到即按内核默认行为瞬时杀进程, 来不及恢复终端 `termios`、刷 QCOW2 元数据或 unlink socket!), `SIGPIPE` 仅依赖 Rust runtime 启动时的默认 `SIG_IGN`.
   - **`SIGWINCH` 独立子进程**: 为监听宿主终端窗口大小变化且不污染多线程 VMM 的进程组/控制终端状态, `sigwinch_listener.rs` 使用 `clone3(CLONE_CLEAR_SIGHAND)` (回退 `fork`) 派生独立子进程, `close_range` 关掉除 `stderr`/`pipe_tx`/`tty` 外的所有 fd, 安装 `Thread::PtyForeground` seccomp 后用 pipe 通知 `virtio-console` Worker, 并在父进程退出导致 pipe `POLLERR` 时自动 `exit(0)`.

2. **`vmm.shutdown` 的 UDS HTTP 响应刷空与 Socket 安全清理 (`cloud-hypervisor/vmm/src/api/mod.rs:983-998, 2143-2171`, `cloud-hypervisor/vmm/src/api/http/mod.rs:402-535`, `cloud-hypervisor/cloud-hypervisor/src/main.rs:1003-1018`)**:
   - **完整握手链路**:
     1. `http-server` 线程收到 `PUT /api/v1/vmm.shutdown`, 通过 `mpsc::channel` + `api_evt` 发给 `vmm` 线程并阻塞在 `response_receiver.recv()`.
     2. `vmm` 线程执行 `vmm.vmm_shutdown()` (完成 VM 停机与设备析构), 向 `response_sender` 发送 `Ok(Empty)`, 闭包返回 `Ok(true)` 使 `control_loop` 退出, `vmm` 线程结束.
     3. `main` 线程从 `vmm_thread_handle.thread_handle.join()` 醒来, 调 **`http_api_graceful_shutdown(api_handle)`** (`cloud-hypervisor/cloud-hypervisor/src/main.rs:1009-1011`): 向 `api_shutdown_fd` 写 `1` 并阻塞 `api_thread.join()`.
     4. `http-server` 线程从 `response_receiver.recv()` 醒来后, 先在当前请求循环内调 `server.respond(...)` 将 `HTTP/1.1 200 OK` 写入 UDS 连接 (或排入 `micro_http::HttpServer` 发送缓冲); 下一轮调 `server.requests()` 时捕获 `api_shutdown_fd` 触发的 `Err(ServerError::ShutdownEvent)`, **显式调用 `server.flush_outgoing_writes()` 刷空所有待发响应字节** (`cloud-hypervisor/vmm/src/api/http/mod.rs:441-452`), 然后才退出 `http-server` 线程!
     5. `api_thread.join()` 返回后, `http_api_graceful_shutdown` 函数末尾在 **`main` 线程上析构 `_locked_listener: Option<LockedUnixListener>`** (`cloud-hypervisor/vmm/src/api/http/mod.rs:528-535` - 专门放在允许 `unlink` 的 `main` 线程而非禁止 `unlink` 的 `http-server` 线程!), 在持有 `<api.sock>.lock` 排他锁保护下安全 unlink `<api.sock>` 与 `<api.sock>.lock`; 若启动参数是 `--api-socket fd=<fd>`, 则 `locked_listener` 为 `None`, 绝不误做路径删除.

3. **按线程角色 Seccomp 安装时机与继承栈教训 (`cloud-hypervisor/vmm/src/seccomp_filters.rs:38-55, 880-1397`, `cloud-hypervisor/virtio-devices/src/seccomp_filters.rs:20-38`)**:
   - CH 定义了 12 种 VMM 线程角色 + 17 种 Virtio Worker 角色, 统一采用 **"父线程预编译 `BpfProgram` -> 子线程入口处 `apply_filter`"** 模式, 使编译错误在 spawn 前同步暴露.
   - 各核心线程精确安装点:
     - `Main` (`cloud-hypervisor/cloud-hypervisor/src/main.rs:954-957`): 在 spawn 完 `event-monitor`、`vmm`、`http-server`、`dbus`、`gdb` **之后**才安装 `Thread::Main` (以及 CLI 初始请求发完后才 `Landlock::restrict_self()`, `main.rs:996-1001`), 避免控制面线程继承 `Main` 的极窄白名单.
     - `HttpApi` / `EventMonitor` / `SignalHandler` / `MigrationWorker` / `MigrateSendPostcopy`: 均在线程闭包第一行、进入业务循环前安装各自 filter (及可选 Landlock).
     - `Vcpu` (`cloud-hypervisor/vmm/src/cpu.rs:1280-1365`): 先执行 `sched_setaffinity` 与 `prctl(PR_SCHED_CORE)` (第 1297 行注释明确指出必须在 seccomp 封禁 `prctl` 前完成 core scheduling cookie 设置), **然后 `apply_filter`**, 再 `register_signal_handler(SIGRTMIN)` 并过 `vcpu_thread_barrier` 进入 `KVM_RUN`.
     - `Virtio*` Worker (`cloud-hypervisor/virtio-devices/src/thread_helper.rs:148-155`): 在线程入口立即 `apply_filter`, 之后才在 `handler.run()` 内调 `EpollHelper::new`、`io_uring` 与 `sched_setaffinity` (因此 Worker filter 被迫放行了 `epoll_create1` 与 `sched_setaffinity`).
   - **CH Seccomp 架构的最大反面教训**:
     1. **`Thread::Vmm` 过早安装导致 BPF 栈式继承膨胀**: `vmm` 线程在启动之初即执行 `apply_filter(&vmm_seccomp_filter)` (`cloud-hypervisor/vmm/src/lib.rs:527-529`), 而后续 `vcpu`、`virtio-*`、`payload_loader`、`migration-worker`、`serial-manager` 全部由 `vmm` 线程 `clone` 派生! 由于 Linux seccomp filter 具有父子强制叠加求交集语义, **`Thread::Vmm` 被迫放行所有子线程所需的全部系统调用与 ioctl** (包括 `SYS_clone`、`SYS_seccomp`、`KVM_RUN`、`io_uring_*`), 且 `payload_loader` 线程甚至没有独立 filter, 直接裸跑在宽泛的 `Thread::Vmm` 权限下 (`cloud-hypervisor/vmm/src/vm.rs:1772-1784`).
     2. **vCPU 同步调 `Arc<Mutex<dyn BusDevice>>` 导致 `Thread::Vcpu` 白名单严重失守**: 因为慢路径设备模拟 (含 guest 触发 PCI 热拔出 `eject_device`、vhost-user 重置/断连、VFIO/iommufd 映射) 直接在 vCPU 线程执行, CH 的 `vcpu_thread_rules` (`cloud-hypervisor/vmm/src/seccomp_filters.rs:998-1066`) 被迫对不可信执行面最贴近的 vCPU 线程放行了 `open`、`openat`、`openat2`、`unlink`、`fsync`、`fallocate`、`sendmsg`、`recvmsg`、`KVM_SET_USER_MEMORY_REGION2` 等高危系统调用!

---

## 6. 对 Dragonball Evolved 生命周期设计的直接启示汇总

1. **证成 `docs/lifecycle.md` 的双层模型与无 `Built`/`Stopped` 取向 (对应 Q1/H1)**: CH 把 `vm.create` 做成无 `Vm` 实例的裸 `Option<VmConfig>`, 把 `vm.shutdown` 做成删 `Vm` 退回合成的 `VmState::Created`, 再加上 `vm_boot` / `vm_create` 半途失败不回滚, 造成了大量的状态假象与 `404`/`409`/`500` 混乱. 将 "构建完成待运行" 与 "冷恢复完成待唤醒" 统一收敛到 `Vmm::Owned { guest: Guest::Paused }`, 并把构建失败严格隔离在按值构造完成之前, 能彻底根除半成品驻留态.
2. **严禁 vCPU 线程同步阻塞在跨线程 `Barrier` 或设备自旋等待上 (对应 Q2/L2/L3)**: CH 的 `VirtioPciDevice` 激活 `Barrier::new(2)` 与 `AcpiShutdownDevice` `while !vcpus_kill_signalled` 自旋睡眠, 是慢路径留在 vCPU 线程同步执行引发环路死锁与 `vcpus_pause_signalled` 撕裂的典型病灶. 本项目由单线程 `vmm-main` 在 `Guest::Busy(Pausing)` 期间持续消费慢路径请求、配合真实内核探针核实的 `immediate_exit` 多段 I/O 收敛循环, 可从构造上消除该类死锁.
3. **强制 `Owner` 无副作用 `Drop` 铁律与显式移交消费分流 (对应 Q5/H3/L1/L4)**: CH `QcowMetadata::drop` 在热迁移提交后无锁清零共享磁盘 `DIRTY` 位, 以及 `release_disk_locks()` 后失败恢复漏掉重加锁, 直接证明了 **"`Drop` 绝不能刷盘或改写共享后端元数据"** 的必要性; 同时 CH 的 `UringDataIo::drop` (排空超时则 `mem::forget` 保留 DMA 缓冲) 与 `LockedUnixListener` (伴生 `.lock` 文件锁门控 `unlink`) 值得直接吸收进本项目的 L4 (`AllExited` 门控 `HostMemory`) 与 API/console UDS 管理中.
4. **退出事实必须用并半格 `ExitFacts` 显式承载, 绝不复用无载荷 `exit_evt` (对应 Q5/L5)**: 避免出现 CH 中 "vCPU 致命错误或 Worker panic 写 `exit_evt` 最终打印 `exited successfully` 并返回退出码 `0`" 的严重可观测性缺陷.
5. **保持 `vcpu` 仅发慢路径通道消息 + `vmm-main` 延后收紧或由独立 spawner 派生线程 (对应 Q8)**: 避免 CH 因 vCPU 直接跑设备代码及 `Thread::Vmm` 父子 BPF 叠加导致的 `vcpu` / `vmm` seccomp 白名单极度膨胀.

# Firecracker VMM 生命周期调研报告 (commit `965ce68f7`)

> 状态: M0 原始调研报告, 由研究子代理生成, 引用未全部人工核对.

本文基于 `firecracker` (`965ce68f7`) 源码逐行核实, 回答 `/code/dragonball-evolved/docs/drafts/lifecycle-research.md` 中的 Q1-Q8, 并重点标注其设计优点、局限以及源码中实际存在的竞态与状态边界缺陷.

---

## 1. Q1: `PrebootApiController` vs `RuntimeApiController`、`VmState` 与操作准入

### 1.1 `Preboot` 与 `Runtime` 的两阶段控制器切分

Firecracker 采用**"两套独立控制器 + 两条不同事件循环"**在编译期结构上隔离启动前配置与运行期控制, 顶层并未将 `Preboot` 与 `Runtime` 合并进同一个枚举状态机:

1. **阶段一 (`PrebootApiController`, 纯阻塞配置循环)**:
   - 在 `firecracker/src/firecracker/src/api_server_adapter.rs:246-258` 中, 若未传 `--config-file`, 主线程调用 `PrebootApiController::build_microvm_from_requests` (`firecracker/src/vmm/src/rpc_interface.rs:392-457`).
   - `PrebootApiController` 仅借用 `&mut VmResources`、`&mut EventManager` 与 `&BpfThreadMap`, 内部维护 `built_vmm: Option<Arc<Mutex<Vmm>>>`、`boot_path: bool` 和 `fatal_error: Option<BuildMicrovmFromRequestsError>` (`firecracker/src/vmm/src/rpc_interface.rs:310-323`).
   - 主循环为 `while preboot_controller.built_vmm.is_none()` (`firecracker/src/vmm/src/rpc_interface.rs:430-452`): 直接在 `from_api.recv()` 上同步阻塞等待 `fc_api` 线程发来的 `ApiRequest`, 随后 `api_event_fd.read()` 消费一次 `EFD_SEMAPHORE` 计数 (`438-440`), 调用 `handle_preboot_request(*req)` (`443`), 将响应发回 `to_api` (`446`). 此时 **`EventManager` 完全不运行**, 也不存在 `Vmm` 实例.
   - 一旦 `StartMicroVm` 或 `LoadSnapshot` 成功构造出 `Arc<Mutex<Vmm>>` 并写入 `self.built_vmm = Some(vmm)`, `while` 循环退出, `PrebootApiController` 连同局部 `vm_resources` 一起销毁, 按值返回 `Arc<Mutex<Vmm>>` (`455-456`).

2. **阶段二 (`RuntimeApiController` + `ApiServerAdapter`, `epoll` 驱动运行期循环)**:
   - `build_result` 返回 `Arc<Mutex<Vmm>>` 后, 主线程先安装 `"vmm"` seccomp filter、启动周期性指标定时器, 随后进入 `ApiServerAdapter::run_microvm` (`firecracker/src/firecracker/src/api_server_adapter.rs:54-88, 263-277`).
   - `RuntimeApiController` 只持有一个字段 `vmm: Arc<Mutex<Vmm>>` (`firecracker/src/vmm/src/rpc_interface.rs:783-785`), 被包在 `ApiServerAdapter` 内注册为 `EventManager` 的 `MutEventSubscriber` (`api_server_adapter.rs:61-68`).
   - 运行期主循环每次调用 `event_manager.run()` 驱动设备与 `vcpus_exit_evt` 事件, 若 `api_event_fd` 可读则在 `ApiServerAdapter::process` 中 `try_recv` 出一条请求暂存至 `self.request`, 紧接着在 `event_manager.run()` 返回后调用 `api_adapter.lock().handle_request(event_manager)` -> `RuntimeApiController::handle_request` (`api_server_adapter.rs:69-86, 90-108, 134-154`).

### 1.2 对外状态空间 (`VmState`) 与冷启动 vs 快照恢复落地状态

Firecracker 对外暴露的状态枚举为 `VmState` (`firecracker/src/vmm/src/vmm_config/instance_info.rs:9-17`), **仅有 3 个状态, 无 `Built`、无 `Pausing`、无 `Stopping`、无 `Stopped`**:
- `VmState::NotStarted` (序列化为 `"Not started"`): `main_exec` 初始化 `InstanceInfo` 时的默认态 (`firecracker/src/firecracker/src/main.rs:364-369`), 在整个 `Preboot` 期间保持不变.
- `VmState::Paused` (序列化为 `"Paused"`): VM 已构建但 vCPU 处于停靠态.
- `VmState::Running` (序列化为 `"Running"`): vCPU 正在执行.

**`InstanceStart` vs `LoadSnapshot` 的状态落地对比**:
- **底层构建器统一落地于 `Paused`**: 无论是冷启动的 `build_microvm_for_boot` (`firecracker/src/vmm/src/builder.rs:402-412`), 还是快照冷恢复的 `build_microvm_from_snapshot` (`firecracker/src/vmm/src/builder.rs:662-672`), 都会先启动 vCPU 线程使其停在 `VcpuRunState::Paused`, 并将 `vmm.instance_info.state` 设为 `VmState::Paused`! (这直接印证了本研究 H1 假设: 冷启动构建完成与快照恢复完成在底层完全共享 `Paused` 表示).
- **`InstanceStart` (`PUT /actions {"action_type": "InstanceStart"}` -> `VmmAction::StartMicroVm`)**: Firecracker 不向外部 API 暴露独立的 `Build` 动作; `PrebootApiController::start_microvm` 调用 `build_and_boot_microvm` (`rpc_interface.rs:711-720`, `builder.rs:455-472`), 在 `build_microvm_for_boot` 返回 `Paused` 的 `Vmm` 后**立即调用 `vmm.resume_vm()`**, 将状态推进到 `VmState::Running` (`src/vmm/src/lib.rs:524-533`).
- **`LoadSnapshot` (`PUT /snapshot/load` -> `VmmAction::LoadSnapshot`)**:
  1. 先检查互斥标记 `if self.boot_path` (`rpc_interface.rs:741-745`): 任何冷启动专属配置 (`ConfigureBootSource`、`UpdateMachineConfiguration`、`InsertBlockDevice`、`InsertNetworkDevice`、`SetBalloonDevice`、`SetVsockDevice` 等, 见 `rpc_interface.rs:570-690`) 都会把 `self.boot_path` 置为 `true`, 此后调用 `LoadSnapshot` 会被直接拒绝 (`LoadSnapshotError::LoadSnapshotNotAllowed`). 反之, `ConfigureLogger`、`ConfigureMetrics`、`ConfigureSerial`、`PutMMDS`、`PatchMMDS` 不会置 `boot_path = true`, 允许在加载快照前配置串口输出与日志.
  2. 调用 `restore_from_snapshot` 构造出处于 `VmState::Paused` 的 `Vmm` (`rpc_interface.rs:748-758`, `persist.rs:398-506`).
  3. 若请求参数 `load_params.resume_vm == true`, 立即调用 `vmm.resume_vm()` 进入 `VmState::Running` (`rpc_interface.rs:760-768`); 若 `resume_vm == false` (默认), 则 `Vmm` 以 **`VmState::Paused`** 交付给 `RuntimeApiController`, 等待客户端后续发 `PATCH /vm {"state": "Resumed"}` (`VmmAction::Resume`) 唤醒 (`api_server/request/snapshot.rs:46-53`).

### 1.3 `Preboot` vs `Runtime` vs `Paused` 的准入拒绝机制

| 阶段或子态 | 准入检查位置 | 允许的操作 | 被拒绝的操作与错误码 |
| :--- | :--- | :--- | :--- |
| `Preboot` (`NotStarted`) | `PrebootApiController::handle_preboot_request` (`rpc_interface.rs:461-559`) | 冷启动资源配置、`ConfigureLogger`/`Metrics`/`Serial`、`PutCpuConfiguration`、`StartMicroVm`、`LoadSnapshot` (要求 `!boot_path`)、只读 `Get*`、`Put/PatchMMDS` | `CreateSnapshot`、`FlushMetrics`、`Pause`、`Resume`、`GetBalloonStats`、`GetMemoryHotplugStatus`、`Update*`、热插拔移除、`SendCtrlAltDel` -> `VmmActionError::OperationNotSupportedPreBoot` (HTTP 400, `parsed_request.rs:236-243`) |
| `Runtime` (`Running` 与 `Paused` 共用) | `RuntimeApiController::handle_request` (`rpc_interface.rs:789-976`) | `Pause`、`Resume`、`CreateSnapshot`、`FlushMetrics`、`SendCtrlAltDel`、`Update*`、`InsertBlock/Pmem/Net/PassthroughDevice` (复用枚举变体转为 PCI/Enclave 热插拔! `856-879`)、`HotUnplug*`、`Get*`、`Put/PatchMMDS` | `ConfigureBootSource`/`Logger`/`Metrics`/`Serial`、`LoadSnapshot`、`PutCpuConfiguration`、`SetBalloon/Enclave/Vsock/Mmds/Entropy/MemoryHotplug`、`StartMicroVm`、`UpdateMachineConfiguration` -> `VmmActionError::OperationNotSupportedPostBoot` (HTTP 400) |
| `Runtime` 内 `Running` vs `Paused` | 仅在 `Vmm::can_snapshot` (`src/vmm/src/lib.rs:506-510`) 及 vCPU 线程内 (`vstate/vcpu.rs:291-305`) | **除 `CreateSnapshot` (及内部 `dump_cpu_config`) 外的所有运行期操作在 `Running` 与 `Paused` 下均放行**! `Pause` 在 `Paused` 下幂等返回 204; `Resume` 在 `Running` 下幂等返回 204 并重踢 virtio 队列 (`lib.rs:529`, `vstate/vcpu.rs:285-289`) | `Running` 下调用 `CreateSnapshot` -> `MicrovmStateError::NotAllowed("snapshot requires a paused microVM")` (HTTP 400) |

### 1.4 Q1 已知缺陷与边界怪癖 (Quirks & Bugs)

1. **`LoadSnapshot(resume_vm: false)` 与 `Pause` 进入 `Paused` 时的事件循环不对称 Bug**:
   - 当通过 `VmmAction::Pause` 进入 `Paused` 时, `ApiServerAdapter::handle_request` (`api_server_adapter.rs:107-128`) 会进入内层 `loop { let req = self.from_api.recv()... }` 阻塞循环, 从而停止调用外层 `event_manager.run()`, 冻结设备 `epoll` 轮询.
   - 但当通过 `LoadSnapshot { resume_vm: false }` 进入 `VmState::Paused` 时, 请求是在 `PrebootApiController` 中处理的! 随后 `ApiServerAdapter::run_microvm` (`api_server_adapter.rs:69-72`) **直接进入外层 `event_manager.run()`**! 这意味着快照恢复后若不立即 `resume_vm`, 虽然 `VmState` 是 `Paused` 且 vCPU 已停靠, 但宿主侧 `EventManager` (TAP 网卡、串口 stdin、balloon 定时器、指标定时器) 实际上处于活跃轮询状态!
2. **`Pause` 失败时仍会误锁进内层 `Paused` 循环**:
   - `api_server_adapter.rs:107-128` 先记录 `let request_is_pause = *api_request == VmmAction::Pause;`, 然后调用 `self._handle_request(...)` (不检查返回值!), 接着无条件执行 `if request_is_pause { loop { ... } }`. 在 Nitro Enclave VM 上 `pause_vm()` 会返回 `Err(NotSupportedOnVmType)` (`src/vmm/src/lib.rs:542-545`), 但 `ApiServerAdapter` 依然会卡进内层 `from_api.recv()` 死等 `Resume`, 导致 Enclave fd 退出事件无法被 `EventManager` 监听!
3. **`Paused` 内层循环漏读 `api_event_fd` 导致 `Resume` 后虚假唤醒警告**:
   - `api_event_fd` 创建时启用了 `EFD_SEMAPHORE` (`api_server_adapter.rs:179`), `fc_api` 每发一条请求都会 `to_vmm_fd.write(1)` (`api_server/mod.rs:174`). 但 `Paused` 内层循环直接 `self.from_api.recv()` 而不读 `api_event_fd` (`api_server_adapter.rs:120-127`). 若暂停期间执行了 N 次 API 调用 (如 `CreateSnapshot` + `Resume`), 恢复运行后 `epoll` 会连续触发 N 次 `ApiServerAdapter::process`, 每次 `try_recv()` 得到 `Empty` 并打印 N 条 `"Got a spurious notification from api thread"` 警告 (`api_server_adapter.rs:144-146`).

---

## 2. Q2: vCPU 线程状态机、kick + `immediate_exit`、慢路径退出与设备/io_uring 排空

### 2.1 vCPU 线程状态机 (`VcpuRunState`、`VcpuEvent`、`VcpuResponse`)

定义在 `firecracker/src/vmm/src/vstate/vcpu.rs:114-121, 219-428, 530-559`:

- **状态枚举 `VcpuRunState`**:
  - `Paused`: 初始状态 (`vstate/vcpu.rs:231`). 阻塞在 `self.event_receiver.recv()` (`320-383`), 响应:
    - `VcpuEvent::Resume` -> 若 `immediate_exit == 1` 则清零并告警 -> 回 `VcpuResponse::Resumed` -> 转 `Running` (`323-336`).
    - `VcpuEvent::Pause` -> 幂等回 `VcpuResponse::Paused` -> 保持 `Paused` (`337-342`).
    - `VcpuEvent::SaveState` -> 执行 `self.kvm_vcpu.save_state()` -> 回 `SavedState` 或 `Error` -> 保持 `Paused` (`343-359`).
    - `VcpuEvent::DumpCpuConfig` -> 回 `DumpedCpuConfig` 或 `Error` -> 保持 `Paused` (`360-375`).
    - `VcpuEvent::Finish` -> 转 `Finished` (无响应, 直接退出循环结束线程, `376`).
  - `Running`: 先在紧循环 `loop { match self.run_emulation() ... }` 中反复调用 `KVM_RUN` (`245-265`). 仅当 `run_emulation()` 返回 `Ok(VcpuEmulation::Interrupted)` (即 `KVM_RUN` 返回 `EINTR`) 时才跳出紧循环, 执行一次非阻塞 `self.event_receiver.try_recv()` (`271-314`):
    - `Ok(VcpuEvent::Pause)` -> 回 `VcpuResponse::Paused` -> (仅 `x86_64`) 调用 `self.kvm_vcpu.kvmclock_ctrl()` -> 转 `Paused` (`273-284`).
    - `Ok(VcpuEvent::Resume)` -> 回 `VcpuResponse::Resumed` -> 保持 `Running` (`285-289`).
    - `Ok(VcpuEvent::SaveState | DumpCpuConfig)` -> 回 `VcpuResponse::NotAllowed(...)` -> 保持 `Running` (`291-305`).
    - `Ok(VcpuEvent::Finish)` -> 直接返回 `VcpuRunState::Finished` (`306`).
    - `Err(TryRecvError::Empty)` -> 保持 `Running` (例如被杂散信号打断时重入 `KVM_RUN`, `313`).
  - **隐式 `Exited` 子循环 (`Vcpu::exit`, `388-404`)**: 当 `run_emulation()` 返回 `Ok(VcpuEmulation::Stopped)` 或 `Err(_)` (或通道断开) 时调用 `self.exit(exit_code)`: 先向共享 `self.exit_evt.write(1)` 通知主线程, 然后进入 `loop { response_sender.send(VcpuResponse::Exited(exit_code)); if let Ok(VcpuEvent::Finish) = event_receiver.recv() { break; } }`, 拒绝一切非 `Finish` 事件并每次重发 `Exited(exit_code)`, 直到收到 `Finish` 后转入 `VcpuRunState::Finished` 退出线程.

### 2.2 Kick 协议 (`SIGRTMIN+0` + `immediate_exit`) 与内存序保证

1. **句柄初始化**: `Vcpu::start_threaded` 在启动线程前通过 `libc::dup` 复制一份 `VcpuFd` 存入主线程持有的 `VcpuHandle` (`firecracker/src/vmm/src/vstate/vcpu.rs:172-180, 192-194`), 从而使主线程能直接读写该 vCPU 的 `kvm_run` 共享映射页 (`set_kvm_immediate_exit`).
2. **信号注册**: 每个 vCPU 线程启动后首先调用 `register_kick_signal_handler`, 为 `sigrtmin() + VCPU_RTSIG_OFFSET` (`SIGRTMIN + 0`) 注册信号处理函数 `handle_signal`, 其内部执行 `fence(Ordering::Acquire)` (`vstate/vcpu.rs:33, 126-134, 199`), 随后在 `barrier.wait()` 同步后才返回主线程 (`vstate/vcpu.rs:201`, `vstate/vm.rs:313`).
3. **两阶段广播暂停 (`KvmVm::pause_vcpus`, `vstate/vm.rs:319-338`)**:
   - 第一步对所有 `VcpuHandle` 调用 `handle.send_event(VcpuEvent::Pause)` (`vstate/vcpu.rs:618-632`):
     1. `self.event_sender.send(event)` 入队通道消息;
     2. `self.vcpu_fd.set_kvm_immediate_exit(1)` 置位 `kvm_run->immediate_exit = 1`;
     3. `fence(Ordering::Release)` 确保通道写入与 `immediate_exit = 1` 对目标线程可见;
     4. `vcpu_thread.kill(sigrtmin() + 0)` 发送 `pthread_kill` 踢出可能阻塞在内核 `KVM_RUN` (含内核态 `HLT`) 中的 vCPU 线程.
   - 第二步遍历所有 `VcpuHandle`, 在 `response_receiver().recv_timeout(RECV_TIMEOUT_SEC)` (30 秒, `src/vmm/src/lib.rs:220`) 上等待全部返回 `Ok(VcpuResponse::Paused)`.

### 2.3 PIO/MMIO 慢路径退出、`Bus` 锁与 `complete_userspace_io` 收敛

- **无跨线程慢路径转发**: Firecracker 的 vCPU 线程自己持有 `Arc<Bus>` (`mmio_bus` 及 x86_64 的 `pio_bus`, 见 `vstate/vcpu.rs:438-458`, `arch/x86_64/vcpu.rs:813-835`). 发生 `KVM_EXIT_IO` 或 `KVM_EXIT_MMIO` 时, **直接在当前 vCPU 线程上同步执行设备读写**: 先拿 `Bus::devices` 读锁与 `Bus::ranges` 读锁定位槽位, 释放 `ranges` 读锁后 `upgrade()` 出 `Arc<Mutex<dyn BusDevice>>` 并加 `Mutex` 锁执行 `read`/`write` (`firecracker/src/vmm/src/vstate/bus.rs:187-216`).
- **为何在 `pause_vm` 期间不会与主线程死锁**: 主线程执行 `Vmm::pause_vm` 时仅持有外层 `Mutex<Vmm>` 与 `KvmVm::vcpus_handles` 的 `Mutex` (`rpc_interface.rs:998`, `vstate/vm.rs:320`), **未持有任何 `BusDevice` 锁**; 因此正在执行 PIO/MMIO 慢退出的 vCPU 线程可以顺利拿到 `BusDevice` 锁并跑完 `handle_kvm_exit`.
- **`complete_userspace_io` 如何保证在进入 `Paused` 前彻底完成**:
  - 关键机制在 `Vcpu::running()` 的紧循环 (`vstate/vcpu.rs:245-265`): 当 PIO/MMIO 处理完毕时, `handle_kvm_exit` 返回 `Ok(VcpuEmulation::Handled)`. 此时 **`running()` 不会去检查 `event_receiver`, 而是继续下一轮 `self.run_emulation()` -> `self.kvm_vcpu.fd.run()` (`KVM_RUN`)**!
  - 即使 `SIGRTMIN+0` 是在用户态模拟 MMIO/PIO 期间送达的 (信号本身已被消费), 由于 `kvm_run->immediate_exit` **仍保持为 `1`**, 下一次调用 `KVM_RUN` 进入内核 `kvm_arch_vcpu_ioctl_run` 时, Linux KVM 会**先执行 `vcpu->arch.complete_userspace_io(vcpu)`** (把刚完成的 `IoIn` / `MmioRead` 数据写回 guest 寄存器并推进 `RIP`), 紧接着检查 `kvm_run->immediate_exit != 0` 并立即返回 `-EINTR` (绝不执行下一条 guest 指令)!
  - Firecracker 专门用单测 `test_immediate_exit_completes_pending_mmio_load` (`vstate/vcpu.rs:1030-1067`, 配合 `arch/x86_64/vcpu.rs:948-978` 的实模式 `mov al, [si]; inc bx; mov [si], al`) 验证了这一内核契约: `MmioRead` 返回后置 `immediate_exit = 1` 再调一次 `run_emulation()`, 返回 `Interrupted`, `AL` 已被填入读取结果、`RIP` 已推进 `MMIO_LOAD_SIZE (2)` 字节, 而下一条 `inc bx` 未被执行 (`BX == 0`).
  - 对于多段拆分 MMIO 或 `REP INS/OUTS`: 若内核 `complete_userspace_io` 因当前指令尚有下一段 I/O 而直接再次返回 `Ok(VcpuExit::Mmio* / Io*)` (而非 `-EINTR`), `run_emulation()` 会继续处理下一段并返回 `Handled` (**期间不清除 `immediate_exit`**), 如此循环直至整条指令的所有分段全部完成并由 `KVM_RUN` 返回 `EINTR`, 随后才跳出循环响应 `VcpuEvent::Pause`!

### 2.4 `immediate_exit` 的清零位置与竞态消除

`immediate_exit` 仅在两处清零:
1. **`run_emulation()` 收到 `EINTR` 时** (`vstate/vcpu.rs:411-415`): 只有 `self.kvm_vcpu.fd.run()` 真正返回 `Err(e) if e.errno() == libc::EINTR` 后才调用 `set_kvm_immediate_exit(0)`. 这根除了"信号在进入 `KVM_RUN` 前到达用户态导致丢失 kick 并永久卡在 `KVM_RUN`"的经典竞态.
2. **`paused()` 收到 `VcpuEvent::Resume` 时兜底清零** (`vstate/vcpu.rs:324-330`, 单测 `1070-1083`):
   - **原因与小瑕疵**: `VcpuHandle::send_event` (`618-632`) 对**所有** `VcpuEvent` (包括在 `Paused` 态下发送的 `SaveState`、`DumpCpuConfig`、重复 `Pause`, 甚至 **`Resume` 本身**!) 都会无条件执行 `set_kvm_immediate_exit(1)` + `kill(SIGRTMIN)`.
   - 这带来一个良性竞态: `send_event(VcpuEvent::Resume)` 先 `event_sender.send(Resume)` 再 `set_kvm_immediate_exit(1)`. 若主线程先完成置 `1`, vCPU 线程在 `paused()` 第 324 行就会看到 `immediate_exit == 1`, 在完全正常的启动或恢复路径上打印一条误导性的 `warn!("Received a VcpuEvent::Resume message with immediate_exit enabled...")` 并将其清零; 若 vCPU 线程先越过第 324 行进入 `KVM_RUN`, 主线程随后置 `1` + `SIGRTMIN` 会让首次 `KVM_RUN` 空退一次 `EINTR`, `running()` 中 `try_recv()` 为 `Empty` 后继续正常运行.

### 2.5 `pause_vm` 时的设备、`io_uring` 与后端静止行为 (重要发现!)

**`Vmm::pause_vm` (`firecracker/src/vmm/src/lib.rs:535-548`) 本身完全不触碰 `DeviceManager`!** 它依赖 `ApiServerAdapter::handle_request` (`api_server_adapter.rs:116-128`) 在 `Pause` 后不再调用 `event_manager.run()`, 从而"隐式"停止轮询主线程上的设备 fd. 各设备的实际静止程度差异极大:

| 设备类型 | `pause_vm` 时的真实行为 | `create_snapshot` (`prepare_save`) 时的排空行为 | `resume_vm` (`kick_virtio_devices`) 时的行为 |
| :--- | :--- | :--- | :--- |
| `virtio-block` (单队列 Inline + `Sync` 引擎) | 读写在 `vmm` 线程同步完成, 停止 `event_manager.run()` 后无在途 I/O; 但**不 `fsync`**, 且停止前已触发的 `queue_evt` 留在内核 eventfd 中未消费 | `BlockWorker::prepare_save(DrainAndFlush)` 执行 `file.flush()` + `file.sync_all()` (`block/virtio/worker.rs:298-316`, `sync_io.rs:164-168`) | `notify_queue_events()` 写 `queue_evt` 重新触发队列处理 (`block/virtio/device.rs:1093`) |
| `virtio-block` (单队列 Inline + `Async` `io_uring`) | **在途 `io_uring` 请求未排空!** 已提交内核的 SQE 在 `Paused` 期间仍由内核异步写 guest 内存并产生 CQE, 只是 `completion_evt` 暂不被 `vmm` 线程消费 | `prepare_save(DrainAndFlush)` 调 `ring.submit_and_wait_all()` + `file.sync_all()`, 再调 `process_async_completion_queue()` 收割 CQE、标记脏页、推进 used ring 并触发 `irqfd` (`worker.rs:298-320`, `async_io.rs:213-235`) | `notify_queue_events()` 唤醒 `queue_evt` |
| `virtio-block` (多队列 Threaded, `num_queues: Some(N)`) | **严重静止漏洞: `pause_vm` 完全没有暂停 `fc_q*` (`blk_worker`) 线程!** 每个队列的 `ThreadedWorker` 拥有独立线程和独立 `EventManager` (`worker.rs:681-708`), 在 `VmState::Paused` 期间仍处于 `WorkerState::Running`, 继续消费 `queue_evt` 和 `io_uring` 完成事件并改写 guest 内存! | `VirtioBlock::prepare_save` 向各 `WorkerHandle` 发 `ControlMsg::Pause(Drain / DrainAndFlush)` (`block/virtio/device.rs:796-805`): worker 从自身 epoll 注销 `queue_evt` 与 `completion_evt`, 排空/刷盘并转入 `WorkerState::Paused` (`worker.rs:591-608`) | `handle.kick(true)` 发 `ControlMsg::Kick { resume: true }`: 若在 `WorkerState::Paused` 则重新注册 epoll 事件回 `Running` 并直接 `process_queue()` (`worker.rs:627-652`) |
| `virtio-net` | 运行在 `vmm` 线程 `EventManager` 上, `Paused` 期间停止收发 TAP 包与限流器 `TimerFd` | `Net::prepare_save` 将延迟缓存的 RX 帧刷入 RX virtqueue (`rx_buffer.finish_frame`), 并将已预解析但未消费的描述符链回退 `next_avail` (`devices/virtio/net/device.rs:1072-1088`) | `notify_queue_events()` 触发 RX/TX 队列 eventfd |
| `virtio-balloon` | 运行在 `vmm` 线程 `EventManager` 上; `stats_timer` (`TimerFd`) 在内核继续计时但不被读取 | 无 `prepare_save` (默认空实现) | 若启用了 free page hinting, 重置命令为 `FREE_PAGE_HINT_DONE` 并踢所有队列 (`devices/virtio/balloon/device.rs:1015-1028`) |
| `virtio-vsock` | 运行在 `vmm` 线程 `EventManager` 上, `Paused` 期间停止 UDS muxer 轮询 | `Vsock::prepare_save` 向 guest 事件队列注入 `VIRTIO_VSOCK_EVENT_TRANSPORT_RESET` 强制重置所有连接 (`devices/virtio/vsock/device.rs:488-496`) | 主动写 `queue_events[TXQ_INDEX]` 以防 `EVENT_IDX` 抑制导致恢复后 TX 挂死 (`vsock/device.rs:467-486`) |
| `Serial` (UART) | Guest TX 在 vCPU 线程持锁非阻塞直写 `Stdout`/`File`, vCPU 停靠后即静止 (不调 `flush`); Guest RX (`stdin`/FIFO) 注册在 `vmm` 线程 `EventManager` 上 (`devices/legacy/serial.rs:368-390`), 随主循环停止读取 | `DeviceManager::serial_state()` 直接读取 `vm_superio::Serial::state()` (含 `in_buffer` FIFO, `device_manager/mod.rs:187-208`, `persist.rs:48-59`) | 恢复主循环后继续按 `epoll` 读取 `stdin`/FIFO |

---

## 3. Q3: 时钟、定时器、IRQChip 以及 `pause_vm` vs `create_snapshot` 的状态提取

### 3.1 提取时机与顶层保存/恢复偏序

- **`pause_vm` 不提取任何 KVM 状态**: `Vmm::pause_vm` 仅停靠 vCPU 线程 (并在 x86_64 vCPU 线程转入 `Paused` 时调一次 `KVM_KVMCLOCK_CTRL`). 全部设备、vCPU 与 VM 内核态的提取**仅发生在 `create_snapshot` -> `Vmm::save_state`** (`firecracker/src/vmm/src/persist.rs:148-184`, `firecracker/src/vmm/src/lib.rs:590-627`).
- **Pause -> Resume 期间的宿主机物理时间流逝**:
  - 在不走快照的原地 `Pause -> Resume` 中, Firecracker **既不调用 `KVM_GET_CLOCK` / `KVM_SET_CLOCK` 补偿 `kvmclock`, 也不调整 vCPU 的 `TSC_OFFSET`**! 因此暂停期间宿主物理 TSC 与 `kvmclock` 仍在后台流逝, 恢复后 guest 单调时钟会直接前跳暂停时长; Firecracker 仅靠 `Pause` 时调用的 `KVM_KVMCLOCK_CTRL` 置位 `PVCLOCK_GUEST_STOPPED` 来阻止 Linux guest 的 soft-lockup watchdog 误报崩溃 (`vstate/vcpu.rs:279-280`, `arch/x86_64/vcpu.rs:323-334`).
- **顶层跨组件保存与恢复顺序 (因果依赖极强)**:
  - **保存顺序 (`Vmm::save_state`, `src/vmm/src/lib.rs:590-627`)**:
    1. `device_manager.save()` **必须最先执行**: 因为 `VirtioBlock::prepare_save`、`Net::prepare_save`、`Vsock::prepare_save` 会排空异步 I/O、改写 guest 内存中的 virtqueue 并通过 `irqfd` 向 KVM 注入中断 (`lib.rs:591-596`, `device_manager/persist.rs:330-335`). 若先存 KVM IRQChip/LAPIC 再存设备, 这些新注入的中断就会丢失! (注: 设备写 virtqueue 产生的用户态脏页位图随后在 `create_snapshot` 第 173 行 `vmm.device_manager.commit_dirty()` 刷入 `GuestMemoryMmap`, 再在 `snapshot_memory_to_path` 中与 `KVM_GET_DIRTY_LOG` 合并落盘, 见 `persist.rs:173-179`, `vstate/vm.rs:619-631`).
    2. `kvm_vm.save_vcpu_states()`: 向每个已暂停的 vCPU 线程发 `VcpuEvent::SaveState`, 由各 vCPU 线程在自身上下文调用 `KvmVcpu::save_state()` (`vstate/vm.rs:363-396`).
    3. `kvm_vm.kvm().save_state()` 与 `kvm_vm.save_state()`: 在 `vmm` 主线程提取 VM 级状态 (`PIT2`、`CLOCK`、`IRQCHIP`).
  - **恢复顺序 (`build_microvm_from_snapshot`, `src/vmm/src/builder.rs:566-676`)**:
    1. 创建 `KvmVm`, 恢复所有 DRAM / Hotpluggable / `virtio-pmem` memslots (**必须在 `create_vcpus` 即 `create_irq_chip` 之前注册完所有 memslot**, 以规避 Linux 6.18+ `kvm_io_bus_register_dev` 引入的 tens of ms SRCU 宽限期等待, 见 `vstate/vm.rs:234-240`, `builder.rs:570-585`).
    2. `create_vcpus`: x86_64 在 `arch_pre_create_vcpus` 中先 `KVM_CREATE_IRQCHIP` + `KVM_CREATE_PIT2(KVM_PIT_SPEAKER_DUMMY)` 再 `KVM_CREATE_VCPU` (`arch/x86_64/vm.rs:117-120, 166-179`); aarch64 则在 `KVM_CREATE_VCPU` 后创建 VGIC (`arch/aarch64/vm.rs:100-107`).
    3. 检查快照 `vcpu_states[0].tsc_khz`: 若与宿主 TSC 频率偏差超过 250 ppm (`TSC_KHZ_TOL_NUMERATOR`), 对所有 vCPU 调用 `KVM_SET_TSC_KHZ` (`builder.rs:588-597`, `arch/x86_64/vcpu.rs:722-737`).
    4. 逐核调用 `vcpu.kvm_vcpu.restore_state(state)` (`builder.rs:601-606`).
    5. `synchronize_tsc_offsets(&vcpus)`: 通过 `KVM_HAS/GET/SET_DEVICE_ATTR(KVM_VCPU_TSC_CTRL, KVM_VCPU_TSC_OFFSET)` (Linux 5.16+) 读取 vCPU 0 的 TSC offset 并覆写到所有 vCPU, 消除逐核写 `MSR_IA32_TSC` 造成的核间 TSC 偏移抖动导致 guest 跨核时间倒退 (`builder.rs:511-542, 608-612`, `arch/x86_64/vcpu.rs:405-447`).
    6. 调用 `kvm_vm.restore_state(&microvm_state.vm_state, clock_realtime)` 恢复 VM 级 `PIT2`、`CLOCK`、`IRQCHIP` (`builder.rs:626`).
    7. `DeviceManager::restore` **必须最后执行** (`builder.rs:633-649`): 因为恢复 `VMGenID` (`do_post_restore_vmgenid`) 和 `VMClock` (`do_post_restore_vmclock`, 递增 `disruption_marker` 与 `vm_generation_counter` 并写 guest 内存页, 见 `devices/acpi/vmclock.rs:122-153`) 会向 guest 注入 GSI 中断通知快照恢复事件; 若先于 `KVM_SET_IRQCHIP` 执行, 该中断会被覆盖丢失!

### 3.2 `KVM_KVMCLOCK_CTRL` 与 `KVM_GET_CLOCK` / `KVM_SET_CLOCK` 细节

1. **`KVM_KVMCLOCK_CTRL`**:
   - **架构与条件**: 仅在 `x86_64` 编译 (`arch/x86_64/vcpu.rs:325-334`), 无前置 capability 检查; 若返回错误 (例如 guest 指定 `no-kvmclock` 未激活 pvclock 导致内核返回 `EINVAL`), 仅记录 `METRICS.vcpu.kvmclock_ctrl_fails` 并打 `warn!`, 不中断流程.
   - **全部 3 个调用点**:
     1. `Vcpu::running()` 收到 `VcpuEvent::Pause` 转入 `Paused` 时 (`vstate/vcpu.rs:279-280`, 在各自 vCPU 线程上调用);
     2. `Vcpu::running()` 命中 GDB 断点返回 `VcpuEmulation::Paused` 时 (`vstate/vcpu.rs:258-259`);
     3. `KvmVcpu::restore_state()` 末尾 (`arch/x86_64/vcpu.rs:804`, 快照恢复时在 `vmm` 主线程上对每个 vCPU 调用).
2. **`KVM_GET_CLOCK` / `KVM_SET_CLOCK` 标志位处理 (`arch/x86_64/vm.rs:141-151, 185`)**:
   - 保存时直接调用 `VmFd::get_clock()` (`KVM_GET_CLOCK`), 原样序列化内核返回的 `kvm_clock_data` (含 `clock`、`realtime` 与 `flags`).
   - 恢复时拷贝 `let mut clock = state.clock;`, **显式重写 `clock.flags`** (剥离了 `KVM_CLOCK_TSC_STABLE` 等其它位!):
     - 若 `LoadSnapshotParams.clock_realtime == false` (默认): 强制设 `clock.flags = 0`, 仅用快照中的 `clock.clock` 恢复单调 pvclock.
     - 若 `clock_realtime == true` (仅 x86_64 支持, aarch64 直接报 `UnsupportedClockRealtime`, `builder.rs:616-618`): 校验快照 `clock.flags & KVM_CLOCK_REALTIME != 0` (否则报 `ClockRealtimeNotInState`), 然后设 `clock.flags = KVM_CLOCK_REALTIME`, 让 KVM 根据快照保存的宿主机 `realtime` 与当前宿主机实时时钟的差值自动前推 `kvmclock`!

### 3.3 x86_64 vCPU 与 VM 精确 ioctl 序列对照

**每核状态 `KvmVcpu::save_state` vs `KvmVcpu::restore_state`** (`firecracker/src/vmm/src/arch/x86_64/vcpu.rs:647-703, 740-806`):

| 序号 | `KvmVcpu::save_state` (暂停的 vCPU 线程执行) | 顺序约束原因 (内核副作用!) | 序号 | `KvmVcpu::restore_state` (`vmm` 主线程执行) | 顺序约束原因 |
| :--- | :--- | :--- | :--- | :--- | :--- |
| 1 | `KVM_GET_MP_STATE` | **有隐式修改内核态的副作用**: 内核调用 `kvm_apic_accept_events()`, 可能修改 vCPU/LAPIC 状态, 必须最先调用 (`650-669`) | 1 | `KVM_SET_CPUID2` | 后续 `MP_STATE`/`SREGS`/`MSRS` 依赖 guest CPUID 特性与 BSP 判定 (`746-764`) |
| 2 | `KVM_GET_REGS` | 读取通用寄存器 (`670`) | 2 | `KVM_SET_MP_STATE` | 恢复运行/HLT/INIT/SIPI 状态 (`765-767`) |
| 3 | `KVM_GET_SREGS` | 读取段/控制寄存器与待决中断位 (`671`) | 3 | `KVM_SET_REGS` | **内核会无条件清空待决异常**, 故必须先于 `SET_VCPU_EVENTS` (`753-754, 768-770`) |
| 4 | `KVM_GET_XSAVE2` (若支持 `Cap::Xsave2`) 或 `KVM_GET_XSAVE` | 读取变长/定长 FPU/AVX/AMX 扩展状态 (`364-393, 672`) | 4 | `KVM_SET_XSAVE` (`set_xsave2`) | 恢复 XSTATE; 注意必须先于 `SET_SREGS`? 实际此处在 `SET_SREGS` 之后: 第 4 步实为 `KVM_SET_SREGS` (`771-773`), 第 5 步为 `KVM_SET_XSAVE` (`775-784`) |
| 5 | `KVM_GET_XCRS` | 读取 XCR0 等扩展控制寄存器 (`673`) | 5 | (承上: 第 4 步 `KVM_SET_SREGS`, 第 5 步 `KVM_SET_XSAVE`, 第 6 步 `KVM_SET_XCRS`, `771-788`) | `SET_SREGS` 恢复 `APIC_BASE`, 必须先于 `SET_LAPIC` (`756-757`) |
| 6 | `KVM_GET_DEBUGREGS` | 读取调试寄存器 (`674-677`) | 7 | `KVM_SET_DEBUGREGS` | 恢复 DR0-DR7 (`789-791`) |
| 7 | `KVM_GET_LAPIC` | **可能更新内核 LAPIC 内部状态**, 须先于 `GET_VCPU_EVENTS` (`657, 678`) | 8 | `KVM_SET_LAPIC` | **必须在 `SET_SREGS` 之后、`SET_MSRS` 之前**: 只有 LAPIC LVT Timer 模式先恢复为 TSC-Deadline, 后续写 `MSR_IA32_TSC_DEADLINE` 才能成功武装内核定时器 (`759-760, 792-793`) |
| 8 | `KVM_GET_TSC_KHZ` + `KVM_GET_CPUID2` | 获取 TSC 频率与过滤零项后的 CPUID (`458-471, 679-683`) | 9 | `KVM_SET_MSRS` (按 chunk 顺序写入) | 先写常规 chunk (含 `MSR_IA32_TSC`、`MSR_IA32_XSS`、`MSR_IA32_XFD` 等), **最后写独立拆出的 deferred chunk (`MSR_IA32_TSC_DEADLINE`)** (`794-799`) |
| 9 | `KVM_GET_MSRS` (`get_msr_chunks`) | 分块读取 `SERIALIZABLE_MSR_RANGES` + 模板/CPUID 推导 MSR (`arch/x86_64/msr.rs:140-241`), 含两项 `TSC_DEADLINE` 特殊处理 (`684`) | 10 | `KVM_SET_VCPU_EVENTS` | 最后恢复待决异常/中断/NMI, 避免被 `SET_REGS` 抹掉 (`800-802`) |
| 10 | `KVM_GET_VCPU_EVENTS` | **必须最后调用** (且其他 vCPU 必须已停), 捕获前序 `GET` ioctl 结算后的最终待决事件 (`653-661, 685-688`) | 11 | `KVM_KVMCLOCK_CTRL` | 防恢复后 guest soft-lockup watchdog (`804`) |

- **`MSR_IA32_TSC_DEADLINE` 的两项特殊处理** (`arch/x86_64/vcpu.rs:53-60, 482-537, 570-574`):
  1. **零值修补 (`fix_zero_tsc_deadline_msr`)**: Firecracker 实测发现快照捕获瞬间有时 `MSR_IA32_TSC_DEADLINE` 已被清零但定时器中断尚未送达 guest, 恢复后该 vCPU 将永远收不到时钟中断. 因此保存时若发现 `MSR_IA32_TSC_DEADLINE == 0`, 会将其强制替换为当前保存的 `MSR_IA32_TSC` 值, 确保恢复瞬间立即触发一次到期中断 (若 guest 并非处于 LAPIC TSC-deadline 模式, KVM 写该 MSR 会忽略).
  2. **延迟分块 (`DEFERRED_MSRS` / `extract_deferred_msrs`)**: KVM 在处理 `MSR_IA32_TSC_DEADLINE` 写入时会读取当前 vCPU 的 `MSR_IA32_TSC` 计算定时器到期时间; 因此保存时将 `MSR_IA32_TSC_DEADLINE` 从原 chunk 中抽离并追加为最后一个独立 `Msrs` chunk, 保证恢复时一定在 `MSR_IA32_TSC` 之后写入.

**整机状态 `KvmVm::save_state` vs `KvmVm::restore_state`** (`firecracker/src/vmm/src/arch/x86_64/vm.rs:137-163, 182-220`):
- **Save**: `KVM_GET_PIT2` -> `KVM_GET_CLOCK` -> `KVM_GET_IRQCHIP(PIC_MASTER)` -> `KVM_GET_IRQCHIP(PIC_SLAVE)` -> `KVM_GET_IRQCHIP(IOAPIC)`. (未对 PIT2 one-shot 状态做任何额外用户态修正).
- **Restore**: `KVM_SET_PIT2` -> `KVM_SET_CLOCK` (重写 flags) -> `KVM_SET_IRQCHIP(PIC_MASTER)` -> `KVM_SET_IRQCHIP(PIC_SLAVE)` -> `KVM_SET_IRQCHIP(IOAPIC)` -> 恢复 `ResourceAllocator` (重置 MSI GSI 分配器以便后续 `DeviceManager::restore` 重放各设备的 `register_irq` 与 `set_gsi_routes`, 见 `vstate/vm.rs:1545-1550`).

---

## 4. Q4、Q5 & Q6: 关机、`SendCtrlAltDel` 与重启策略、析构顺序/`Drop` 陷阱及 UFFD/memfd 移交

### 4.1 Q4 & Q5: `FcExitCode`、`Vmm::stop` 与完整析构时序 (`stop` vs `Drop`)

1. **`FcExitCode` 变体清单** (`firecracker/src/vmm/src/lib.rs:188-215`):
   - `Ok = 0`, `GenericError = 1`, `UnexpectedError = 2`, `BadSyscall = 148`, `SIGBUS = 149`, `SIGSEGV = 150`, `SIGXFSZ = 151`, `BadConfiguration = 152`, `ArgParsing = 153`, `SIGXCPU = 154`, `SIGPIPE = 155` (实际未用于退出), `SIGHUP = 156`, `SIGILL = 157`.
2. **`Vmm::stop(exit_code)` 的极简职责** (`src/vmm/src/lib.rs:788-793`):
   - **仅仅执行 `self.shutdown_exit_code = Some(exit_code);`**, 不做任何线程停靠、刷盘或资源释放!
3. **退出信号汇聚 (`Vmm::process`, `src/vmm/src/lib.rs:951-980`)**:
   - 当任一 vCPU 调用 `Vcpu::exit(code)` 写 `exit_evt` (`vstate/vcpu.rs:389`), 或 x86 `i8042` 收到 `0xfe` 写 `reset_evt` (`vcpus_exit_evt` 的克隆, `device_manager/mod.rs:226-230`), 主线程 `EventManager` 唤醒 `Vmm::process`.
   - `Vmm::process` 读空 `vcpus_exit_evt`, 非阻塞遍历所有 `handle.response_receiver().try_iter()` 查找 `VcpuResponse::Exited(status)`: 若发现任何 `status != FcExitCode::Ok` 则优先采用该错误码跳出; 若全部为 `Ok` 或没有任何 `Exited` 消息 (即 `i8042` 触发退出), 则采用 `FcExitCode::Ok`, 调用 `self.stop(exit_code)`.
   - 外层事件循环 (`api_server_adapter.rs:81-85` 或 `main.rs:696-700`) 检测到 `locked_vmm.shutdown_exit_code()` 为 `Some(...)` 后跳出主循环.
4. **真正的拆解顺序全部藏在作用域退出的 `Drop` 中! (`run_with_api` -> `Vmm::drop` -> 字段隐式 `Drop`)**:
   - **第 1 步 (先关 API 线程!)**: 在 `api_server_adapter.rs:276-285` 中, 因为 `event_manager` 内部仍持有 `Arc<Mutex<Vmm>>` 订阅者引用, `run_microvm` 返回时 **`Vmm::drop` 尚未运行**! 主线程先执行 `api_kill_switch.write(1)` + `api_thread.join()` (`279-282`) 关停 `fc_api` 线程.
   - **第 2 步 (`Vmm::drop`, `src/vmm/src/lib.rs:907-932`)**: `run_with_api` 结束析构 `event_manager` 时释放最后一个 `Arc<Mutex<Vmm>>`, 触发 `Vmm::drop`:
     1. `kvm_vm.shutdown_vcpus()` (`lib.rs:911`, `vstate/vm.rs:436-445`): 向所有 vCPU 发 `VcpuEvent::Finish` + `immediate_exit = 1` + `SIGRTMIN+0`, 然后调用 `handles.clear()`, 按顺序触发每个 `VcpuHandle::drop` (`vstate/vcpu.rs:642-666`) 等待 vCPU 线程退出并 `join()`.
     2. `self.device_manager.commit_dirty()` (`lib.rs:915`).
     3. `std::io::stdin().lock().set_canon_mode()` 恢复终端规范模式 (`lib.rs:917-919`).
     4. `METRICS.write()` 刷出最终指标 (`lib.rs:922-924`).
   - **第 3 步 (`Vmm` 字段按声明序隐式 `Drop`, `src/vmm/src/lib.rs:314-328`)**:
     1. 先 drop `vm: Vm` (`Arc<KvmVm>`): 注意此时已激活的 VirtIO 设备 (`ActiveState.mem`) 仍持有 `GuestMemoryMmap` 的 `Arc` 克隆, `VirtioMem`/`Pmem`/`MsixVectorGroup` 也可能持有 `Arc<KvmVm>`, 因此客体内存 `munmap` (`RawGuestRegionMmap::drop`) **不会**在设备线程停机前提前发生.
     2. 后 drop `device_manager: DeviceManager` -> 触发 `VirtioBlock::drop` (`firecracker/src/vmm/src/devices/virtio/block/virtio/device.rs:1117-1161`):
        - 若 `CacheType::Unsafe` -> `FlushMode::Drain` (排空在途 `io_uring` 请求并丢弃 CQE, 不做 `fsync`);
        - 若 `CacheType::Writeback` -> `FlushMode::DrainAndFlush` (排空后调用 `file.flush()` + `file.sync_all()`, `async_io.rs:226-235`, `sync_io.rs:164-168`);
        - 若为多队列 `Threaded` 模式, 向每个 `WorkerHandle` 发 `ControlMsg::Finish(flush_mode)` 并同步 `self.join.join()` (`block/virtio/worker.rs:451-463`).
     3. 所有设备释放完 `GuestMemoryMmap` 后, `RawGuestRegionMmap::drop` 执行 `munmap`.

### 4.2 Q5 并发故障丢失与悬挂线程阻塞/崩溃风险 (对本项目的核心警示!)

1. **悬挂 vCPU 线程触发 `Drop` 内 `panic!` (`abort`) 导致 `Writeback` 磁盘漏刷盘**:
   - `VcpuHandle::drop` (`vstate/vcpu.rs:649-665`) 使用 `VCPU_JOIN_TIMEOUT = 1s` (`36`) 等待 `response_receiver` 断开; 一旦超时 (例如外部 UFFD handler 崩溃导致 vCPU 线程在内核缺页路径无限睡眠), 第 656 行直接执行 **`panic!("Timed out waiting for vCPU thread '{name}' to exit")`**!
   - 由于 Firecracker 编译配置为 `panic = "abort"` (`main.rs:133`), 该 panic 会触发 panic hook (仅恢复 stdin 模式与写 metrics, `main.rs:135-153`) 后直接 `SIGABRT` 终止进程, **`Vmm` 字段析构中的 `VirtioBlock::drop` 被彻底跳过, `CacheType::Writeback` 块设备的在途 `io_uring` 写与 `fsync` 全部丢失**!
2. **悬挂 `blk_worker` 线程无限阻塞进程退出**:
   - 与 `VcpuHandle::drop` 有 1 秒超时相反, `WorkerHandle::finish` (`block/virtio/worker.rs:451-463`) 调用的是**无超时的 `self.join.join()`**! 若底层存储卡死 (D 态), Firecracker 停机析构将永久挂死.
3. **并发退出事实丢失 (无 `ExitFacts` 并半格)**:
   - `Vmm::process` (`src/vmm/src/lib.rs:957-978`) 只在首次读到 `vcpus_exit_evt` 的那一刻非阻塞 `try_iter()` 扫描一次通道. 若 vCPU 0 刚写了 `i8042` 复位 (`reset_evt.write(1)` 不产生 `VcpuResponse::Exited`), 或 vCPU 0 正常退出 (`Ok`), 而微秒级并发的 vCPU 1 命中致命错误 (`VcpuResponse::Exited(GenericError)`) 尚未入队通道, `Vmm::process` 会直接拍板 `self.stop(FcExitCode::Ok)`, 随后在 `VcpuHandle::drop` (`vstate/vcpu.rs:660-662`) 中把 vCPU 1 发来的 `Exited(GenericError)` 当作杂散响应直接丢弃 (`"Discarding unexpected vCPU response during teardown"`), 导致致命错误退出码被吞成 `0`!

### 4.3 Q6: `SendCtrlAltDel` 与 Guest 重启/三重点故障策略 (`RebootPolicy::Exit`)

Firecracker 严格奉行"单进程单生命周期", **不支持任何原地重启/硬复位**, 所有关机或重启路径最终都退出 VMM 进程, 但不同触发源的退出机制与退出码有明显差异:

1. **宿主协作关机 `SendCtrlAltDel` (`PUT /actions {"action_type": "SendCtrlAltDel"}`)**:
   - `x86_64` 向 `I8042Device` 键盘缓冲区推入 4 字节扫描码 (`0x14`, `0x11`, `0xE0`, `0x71`) 并写 `kbd_interrupt_evt` 触发 GSI 1 中断 (`src/vmm/src/lib.rs:551-563`, `devices/legacy/i8042.rs:138-148`); `aarch64` 则拉高 PL061 GPIO 虚拟电源键引脚 (`lib.rs:565-586`).
   - **无超时升级**: Firecracker 不设任何宿主倒计时定时器; 若 guest 内核忽略 `Ctrl+Alt+Del`, VM 会一直运行, 完全由外部编排器决定何时强杀进程.
2. **Guest `i8042` 复位 (`outb(0xfe, 0x64)` / `CMD_RESET_CPU`)**:
   - Firecracker 的 x86_64 ACPI FADT 启用了 `FADT_F_HW_REDUCED_ACPI` (`src/vmm/src/acpi/mod.rs:110-112`), 未提供 PM1a S5 关机寄存器或 ACPI `RESET_REG`, 因此 Linux guest 无论执行 `reboot` 还是 `poweroff` (经 `Ctrl+Alt+Del` 触发 init reboot), 最终都会向 `0x64` 端口写入 `0xfe`.
   - `I8042Device::write` (`devices/legacy/i8042.rs:258-267`) 直接向 `self.reset_evt` (即 `vcpus_exit_evt`) 写入 `1`, **立即返回 `None` (`Ok(VcpuEmulation::Handled)`)**! 注意一个微妙现象: 触发复位的这颗 vCPU **并不会自己停下**, 它会继续重入 `KVM_RUN` 执行后续 guest 指令 (通常是 `hlt` 循环), 直到 `vmm` 主线程被 `vcpus_exit_evt` 唤醒、设 `stop(FcExitCode::Ok)` 并在 `Vmm::drop` 中发 `SIGRTMIN` 把它踢停! 最终退出码为 `FcExitCode::Ok (0)`.
3. **`KVM_EXIT_SYSTEM_EVENT` (`vstate/vcpu.rs:482-501`)**:
   - `KVM_SYSTEM_EVENT_RESET` 与 `KVM_SYSTEM_EVENT_SHUTDOWN` (主要由 `aarch64` PSCI `SYSTEM_RESET` / `SYSTEM_OFF` 触发) 均被映射为 `Ok(VcpuEmulation::Stopped)` -> `Vcpu::exit(FcExitCode::Ok)` -> 进程以退出码 `0` 正常退出.
   - 其它 `KVM_SYSTEM_EVENT_*` (如 `CRASH`) 被判为 `Err(VcpuError::FaultyKvmExit)` -> `Vcpu::exit(FcExitCode::GenericError)` (退出码 `1`).
4. **Triple Fault (`VcpuExit::Shutdown` / `KVM_EXIT_SHUTDOWN`, x86_64)**:
   - **不被视为正常重启!** 在 `handle_kvm_exit` -> `Peripherals::run_arch_emulation` (`arch/x86_64/vcpu.rs:836-843`, 单测确认见 `vstate/vcpu.rs:725-729`) 中, `VcpuExit::Shutdown` 落入未处理分支 `Err(VcpuError::UnhandledKvmExit("Shutdown"))`, 递增 `METRICS.vcpu.failures`, 触发 `Vcpu::exit(FcExitCode::GenericError)`, 进程以错误码 **`1`** 退出!

### 4.4 Q5/Q7 补充: UFFD 与 `SharedMemfd` 跨进程 UDS 移交握手 (`mem_backend.rs`)

Firecracker 没有 VMM 进程间热升级 (`Handover`) 移交 KVM/设备 fd 的机制, 但在内存后端上实现了通过 UDS `SCM_RIGHTS` 向外部进程移交 `userfaultfd` 与 `memfd` 的 `Handshake` 协议 (`firecracker/src/vmm/src/mem_backend.rs:55-136`):

- **三种移交场景与 fd 顺序契约**:
  1. 快照恢复 `MemBackendType::Uffd` (`src/vmm/src/persist.rs:631-641`): 创建匿名内存并注册 `Uffd` (开启 `FeatureFlags::EVENT_REMOVE` 以感知 balloon `MADV_DONTNEED`, `non_blocking(true)`, `user_mode_only(false)`, `persist.rs:666-687`), 连接到 `mem_uds_path`, 通过单条 `send_with_fds` 发送 JSON 序列化的 `Vec<GuestRegionMapping>` + `[uffd.as_raw_fd()]`.
  2. 快照恢复 `MemBackendType::SharedMemfd` (`src/vmm/src/persist.rs:645-663`): 创建覆盖全部 guest 内存总大小的单一 `MemfdBacking`, `MAP_SHARED` 映射各 region 并注册 `Uffd`, 发送 JSON mappings + **`[uffd.as_raw_fd(), backing.file.as_raw_fd()]` (严格 ABI 顺序: `uffd` 在前, `memfd` 在后)**.
  3. 冷启动配置 `machine_config.mem_backend = SharedMemfd` (`src/vmm/src/builder.rs:421-441`): 在 `build_microvm_for_boot` 的**最后一步可失败操作** (所有设备和 vCPU 线程创建完毕后、`resume_vm` 之前) 发送 JSON mappings + `[backing.file.as_raw_fd()]`.
- **生命周期同步技巧与局限**:
  - **故意泄漏连接 socket (`forget(socket)`, `mem_backend.rs:129-132`)**: `send_with_fds` 返回后立即调用 `std::mem::forget(socket)`, 让该 `UnixStream` fd 在 Firecracker 整个进程生命周期内保持打开! 原因是若发送后立即 `close` 连接, 内核在 UDS 上的连接关闭事件可能与载荷消息竞态, 导致对端收到连接断开而漏读 mappings.
  - **本进程保留副本与 vhost-user 安全门控**: Firecracker 在 `VmCommon.uffd` 中同样保留 `Option<Uffd>` 句柄 (`vstate/vm.rs:95`, `builder.rs:574`), 并在 `KvmVm::vhost_user_memory_shareable` (`vstate/vm.rs:598-605`) 中强制规定: 只要 `self.common.uffd.is_some()`, **禁止热插拔 vhost-user 设备** (因为外部 vhost-user 后端直接 mmap `SharedMemfd` 时不受 Firecracker 进程页表上的 `uffd` 保护, 会把尚未填充的缺页直接读成全 0 空洞!).
  - **无反向存活监控**: Firecracker 不监听 UFFD handler 崩溃; 官方注释 (`mem_backend.rs:99-125`) 要求外部 handler 通过 UDS `getsockopt(SO_PEERCRED)` 获取 Firecracker PID, 在自身崩溃时主动杀死 Firecracker, 否则 guest 将在缺页处永久冻结 (进而导致停机时触发前述 `VcpuHandle::drop` 1 秒超时 `panic!` abort).

---

## 5. Q7 & Q8: 构建/恢复失败隔离、信号处理、退出前 HTTP 应答保证与按线程 Seccomp

### 5.1 Q7: API 模式下 `build_microvm_for_boot` 与 `restore_from_snapshot` 的失败行为

Firecracker 在 `PrebootApiController` (`firecracker/src/vmm/src/rpc_interface.rs:430-453, 695-778`) 中对构建失败和恢复失败采取了**不对称策略**:

1. **冷启动 `StartMicroVm` (`build_and_boot_microvm` = `build_microvm_for_boot` + `resume_vm`, `rpc_interface.rs:711-730`)**:
   - **若失败发生在 `build_microvm_for_boot` 阶段** (除 `StartMicrovmError::Resume(_)` 以外的所有错误, 如缺少内核配置、内核文件损坏、KVM/设备初始化失败、甚至 `SharedMemfd` UDS 握手失败):
     - `self.fatal_error` **保持 `None`**, 错误包装为 HTTP `400 Bad Request` 发回客户端, **Firecracker 进程保持存活并留在 `Preboot` 循环中**, 允许客户端修正配置后重试 `InstanceStart`!
     - **隐藏的状态污染 Bug**: 虽然 `builder.rs:200` 特意 clone 了 `boot_cmdline` 以防失败污染原配置, 但 `build_microvm_for_boot` 接收的是 `&mut EventManager` 和内含 `Arc<Mutex<Device>>` 的 `&VmResources`! 在失败发生前:
       1. `DeviceManager::new` 已将新创建的 `SerialDevice` (`stdin`) `add_subscriber` 进了 `event_manager` (`device_manager/mod.rs:183`);
       2. `attach_block_devices` 已对 `vm_resources.block.devices` 中的 `Block` 原地调用了 `spawn_worker` 启动后台线程 (`builder.rs:830-834`);
       3. `register_mmio_virtio` 已将前面成功挂载的设备 `add_subscriber` 进了 `event_manager` (`device_manager/mmio.rs:237`), 且 `MMIODevice` 没有 `Drop` 去 `remove_subscriber`!
       因此半途失败后重试 `InstanceStart` 会导致 `event_manager` 中残留旧 `SerialDevice` / 设备订阅者及已启动的 `blk_worker` 线程!
   - **若失败发生在最后的 `vmm.resume_vm()` 阶段 (`StartMicrovmError::Resume(_)`, `rpc_interface.rs:721-728`)**:
     - 置 `self.fatal_error = Some(BuildMicrovmFromRequestsError::Resume)` ("We consider the process too dirty to build another one"), 先通过 `to_api.send` 回复 HTTP 400, 随即跳出 `Preboot` 循环并**终止进程** (`FcExitCode::GenericError = 1`).
2. **快照恢复 `LoadSnapshot` (`restore_from_snapshot` + 可选 `resume_vm`, `rpc_interface.rs:735-778`)**:
   - 仅当 `self.boot_path == true` (`LoadSnapshotNotAllowed`) 时留在 `Preboot` 存活 (`741-745`).
   - 一旦进入 `restore_from_snapshot`, **任何一步失败** (哪怕只是快照文件路径不存在或版本校验失败!) 都会触发 `.inspect_err(|_| self.fatal_error = Some(BuildMicrovmFromRequestsError::Restore))` (`755-758`), 在回复 HTTP 400 后**立即退出整个进程** (`exit_code = 1`), 绝不允许重试 (因为 `restore_from_snapshot` 会原地覆盖 `self.vm_resources` 的 `machine_config` 与设备表).

### 5.2 Q8: 信号处理 (`SIGTERM`/`SIGINT`/`SIGBUS`/`SIGSYS` 等)

信号注册集中在 `main_exec` 启动早期的 `register_signal_handlers()` (`firecracker/src/firecracker/src/main.rs:341`, `firecracker/src/vmm/src/signal_handler.rs:157-171`) 以及每个 vCPU 线程的 `register_kick_signal_handler()` (`vstate/vcpu.rs:126-134`):

- **`SIGTERM` 与 `SIGINT`: 完全未注册处理器 (`SIG_DFL`)!**
  - 代码中没有任何 `SIGTERM` 或 `SIGINT` 捕获逻辑. 向 Firecracker 发送 `SIGTERM` 或 `SIGINT` 会由 Linux 内核直接默认杀死进程: **不会执行 `Vmm::drop`、不会排空或 `fsync` `Writeback` 块设备、不会刷出 `METRICS`、不会恢复宿主机终端 `stdin` 规范模式, 也不会删除 `--api-sock` 套接字文件**!
- **致命/资源限制信号 (`SIGSYS`, `SIGBUS`, `SIGSEGV`, `SIGXFSZ`, `SIGXCPU`, `SIGHUP`, `SIGILL`)**:
  - 统一由宏 `generate_handler!` 生成 (`signal_handler.rs:31-131`):
    1. 置对应信号指标为 `1` (`METRICS.signals.*` 或 `METRICS.seccomp.num_faults`);
    2. 调用 `error_unrestricted!` 打日志; 若为 `SIGSYS`, `log_sigsys_err` (`61-74`) 校验 `si_code == SYS_SECCOMP_CODE (1)` 并从 `siginfo_t` 偏移 `6 * sizeof(i32)` 处读取违规 `si_syscall` 编号打印日志;
    3. 在 `exit_with_code` (`22-29`) 中调用 `METRICS.write()`, 随后直接调用 **`libc::_exit(exit_code as i32)`** 立即终结进程 (跳过所有 Rust 析构).
  - **异步信号安全隐患**: 尽管 `SIGPIPE` 处理器 (`134-151`) 专门写注释指出不能在信号处理器内打日志以免重入 logger 死锁 (仅执行原子 `METRICS.signals.sigpipe.inc()` 后返回, 交由调用方处理 `EPIPE`), 但 `SIGSYS`/`SIGBUS`/`SIGSEGV`/`SIGHUP` 处理器却在信号上下文中调用了非 async-signal-safe 的格式化日志 `error_unrestricted!` 与文件 I/O `METRICS.write()`, 若信号恰好打断持锁打日志的线程仍存在死锁风险.
- **`SIGRTMIN + 0`**: 用于跨线程踢 vCPU 退出 `KVM_RUN`, 信号处理器内仅含 `fence(Ordering::Acquire)` (`vstate/vcpu.rs:127-131`), 完全 async-signal-safe.

### 5.3 Q8: 进程退出前 API 线程的 HTTP 响应刷出保证

1. Firecracker 没有同步关机 HTTP 接口 (`SendCtrlAltDel` 只是注入按键后立即返回 `204 No Content`, VM 随后异步退出). 真正"一条 HTTP 请求同步导致进程退出"的场景是 `Preboot` 阶段的致命失败 (`LoadSnapshot` 失败或 `StartMicroVm` 的 `Resume` 失败).
2. **主线程与 `fc_api` 线程的退出收尾握手** (`api_server_adapter.rs:210-225, 279-284`, `api_server/mod.rs:92-119, 171-185`):
   - `fc_api` 线程在 `serve_vmm_action_request` 中发送请求后, 会同步阻塞在 `self.vmm_response_receiver.recv()` (`api_server/mod.rs:175`).
   - 主线程无论在 `Preboot` 命中 `fatal_error` (`rpc_interface.rs:446-451`) 还是在 `Runtime` 处理完请求后发现 `shutdown_exit_code` (`api_server_adapter.rs:76-85, 99-103`), **都必定先调用 `to_api.send(Box::new(response))`**, 然后才退出运行循环.
   - 主线程退出运行循环后, 向注册在 `HttpServer` epoll 上的 `api_kill_switch` (`EventFd`) 写入 `1`, 并**阻塞在 `api_thread.join()`** (`api_server_adapter.rs:279-282`).
   - 在 `fc_api` 线程中, 当前正在处理的请求从 `vmm_response_receiver.recv()` 拿到结果后立即执行 `server.respond(response)` 将响应写入 `micro_http` 连接缓冲 (`api_server/mod.rs:109-113`); 下一轮循环调用 `server.requests()` 时检测到 kill switch 返回 `Err(ServerError::ShutdownEvent)`, 此时 `ApiServer::run` **显式调用 `server.flush_outgoing_writes()`** (`api_server/mod.rs:95-98`) 将所有待发 HTTP 响应字节刷入内核 UDS 套接字缓冲, 随后返回并解除主线程 `api_thread.join()` 阻塞!
   - **注意**: Firecracker 退出时**不会 `unlink` 清理 `--api-sock` 路径** (启动前若路径已存在则直接报 `AddrInUse` -> `FailedToBindSocket`, `api_server_adapter.rs:194-199`).

### 5.4 Q8: 四类线程角色的 Seccomp BPF 精确安装时机

Firecracker 将线程划分为 4 个类别: `["vmm", "api", "vcpu", "blk_worker"]` (前 3 个必选, `blk_worker` 可选, 见 `firecracker/src/firecracker/src/seccomp.rs:10-11, 82-108`). 过滤器在 `main_exec` 单线程阶段统一反序列化 (`main.rs:380-385`), 每类线程通过 `prctl(PR_SET_NO_NEW_PRIVS, 1)` + `syscall(SYS_seccomp, SECCOMP_SET_MODE_FILTER, 0, ptr)` (不带 `TSYNC`) 独立安装各自 BPF (`firecracker/src/vmm/src/seccomp.rs:95-138`):

| 线程角色 (线程名) | 创建时机 | 安装前完成的特权/初始化操作 | `apply_filter` 精确位置 | 安装后才进入的负载与安全边界评价 |
| :--- | :--- | :--- | :--- | :--- |
| `api` (`fc_api`) | `run_with_api` 启动时 (`api_server_adapter.rs:215-225`, `--no-api` 时不创建且剔除该 filter) | 主线程已完成 UDS `bind`/`listen` (`HttpServer::new`) 与 `add_kill_switch` | `ApiServer::run` 开头 (`src/firecracker/src/api_server/mod.rs:77-82`) | **严密**: 在 `server.start_server()` 注册监听 fd 接收任何外部 HTTP 字节之前即完成沙箱化 |
| `vcpu` (`fc_vcpu {i}`) | `build_microvm_for_boot` (`builder.rs:402`) 或 `build_microvm_from_snapshot` (`builder.rs:662`) 末尾 | 主线程已完成全部 KVM vCPU 创建与寄存器/CPUID/MSR 配置; 子线程内先完成 `register_kick_signal_handler` (`sigaction`) 与 `barrier.wait()` (`vstate/vcpu.rs:199-201`) | `Vcpu::run` 首行 (`src/vmm/src/vstate/vcpu.rs:223-228`), 早于 `VcpuRunState::Paused` 循环 | **严密**: 在收到 `VcpuEvent::Resume` 及首次调用 `KVM_RUN` 执行不可信 guest 代码前已完成安装 |
| `blk_worker` (`fc_q{q}_{id}`) | 冷启动 `attach_block_devices` (`builder.rs:833`)、快照恢复 `DeviceManager::restore` (`device_manager/persist.rs:530`) 或运行期热插拔 (`device_manager/mod.rs:664`) | 子线程内先执行 `EventManager::new()` 调用 `epoll_create1` (BPF 规则禁止安装后再调 `epoll_create1`, 见注释) | `WorkerHandle::spawn` 闭包内 (`src/vmm/src/devices/virtio/block/virtio/worker.rs:348-355`) | **严密**: 在进入 `run_worker_loop` (`WorkerState::Parked`) 接收 `BlockWorker` 数据面资源前已完成安装 (注: 支持热插拔意味着 `"vmm"` filter 必须放行 `clone`/`clone3`) |
| `vmm` (主线程) | 进程主线程 | 解析参数、注册信号、扩充 fd 表、**完整跑完 `PrebootApiController` 所有请求 (含打开磁盘/内核/TAP、解析反序列化快照文件、连接 UFFD UDS、全部 KVM VM/vCPU 初始化 ioctl、甚至调用 `resume_vm()`!)** | `run_with_api` 的 `build_result.and_then(...)` 首行 (`api_server_adapter.rs:264-269`) 或 `run_without_api` (`main.rs:674-679`) | **存在两处时间窗局限**: (1) 整个 `Preboot` 阶段 (含解析快照文件 `Snapshot::load`) 主线程无 `"vmm"` seccomp 保护; (2) `build_and_boot_microvm` (`builder.rs:468`) 与 `load_snapshot(resume_vm: true)` (`rpc_interface.rs:763`) 在安装 `"vmm"` filter **之前**就调用了 `resume_vm()` 让受限的 `fc_vcpu` 线程开始跑 guest 指令, 直到返回外层才给主线程套上 `"vmm"` filter (但此时主线程尚未进入 `event_manager.run()` 处理设备请求) |

---

## 6. 对 Dragonball Evolved 生命周期设计的启示小结

1. **优点值得借鉴**:
   - 冷启动构建器 (`build_microvm_for_boot`) 与快照恢复构建器 (`build_microvm_from_snapshot`) 统一产出处于 `Paused` 态的 VM, 再由外层决定是否立即 `resume_vm()`, 极大简化了构建与恢复的汇合点 (支撑 H1).
   - 先集中注册全部 memslots (含 `pmem` 与 `hotpluggable`) 再创建 IRQChip 与 vCPU (`vstate/vm.rs:234-240`), 规避 Linux 6.18+ SRCU 延迟 (与 `docs/kvm-boot-ordering.md` 一致).
   - `immediate_exit = 1` + Release/Acquire fence + `SIGRTMIN`, 且仅在 `KVM_RUN` 返回 `EINTR` 时清零 `immediate_exit`, 利用额外一次 `KVM_RUN` 干净收敛内核 `complete_userspace_io` (`vstate/vcpu.rs:1030-1067`, 强力支撑 H4).
   - 快照保存时严格保证 "`DeviceManager::save` (`prepare_save` 排空并注入中断) -> `vCPU` (`MP_STATE` 最先、`VCPU_EVENTS` 最后、`TSC_DEADLINE` 独立延迟分块) -> `VM`", 恢复时严格逆序 "`vCPU` (+ 核间 `TSC_OFFSET` 同步) -> `VM` -> `DeviceManager::restore` (`VMGenID`/`VMClock` 最后注入中断)".
   - `ApiServer` 退出前通过 `kill_switch` + `flush_outgoing_writes()` + `api_thread.join()` 确保 HTTP 响应完整刷入内核 UDS 缓冲 (支撑 H5).

2. **缺陷应在 Dragonball Evolved 中从构造上规避**:
   - **摒弃"只停主线程 epoll、不停独立 Worker 线程与在途 `io_uring`"的伪 `Paused`**: `Guest::Paused` 必须满足 L2 (`AllParked`), 所有块设备 Worker 与异步 `io_uring` 必须在进入 `Paused` 的两阶段静止协议中排空停靠, 而不是拖到 `create_snapshot` 才调用 `prepare_save`.
   - **修复原地 `Pause -> Resume` 的时钟跳变**: 不仅需要 `KVM_KVMCLOCK_CTRL`, 还应在暂停/恢复跨越时妥善处理 `kvmclock` 与 TSC 连续性 (L2 试验台重点验证).
   - **禁止在 `Drop` 中塞入刷盘、`panic!` 超时与无界 `join`**: Firecracker 在 `VcpuHandle::drop` 超时 `panic!` (`abort`) 直接跳过 `VirtioBlock::drop` 刷盘, 以及 `WorkerHandle::finish` 无界 `join` 卡死进程、并发退出丢失错误码、未捕获 `SIGTERM`/`SIGINT` 等问题, 充分证明必须采用显式 `Stopping` 状态机 + `AllExited` 证明门控 `HostMemory` 释放 + `ExitFacts` 并半格 (支撑 L3、L4、L5、H3).
   - **构建/恢复失败必须零副作用回滚**: 避免在可回滚阶段原地污染 `EventManager` 与共享设备句柄 (支撑 L7).

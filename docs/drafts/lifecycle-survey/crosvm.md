# crosvm 生命周期、静止移交、快照与进程外壳调研报告 (Q1-Q8)

> 状态: M0 原始调研报告, 由研究子代理生成, 引用未全部人工核对.

> 代码基线: `crosvm` commit `9596d8cb7`.

---

## 概览

- **进程与线程拓扑**: Linux 下 crosvm 默认采用 "单主进程控制面 + 每设备独立 `minijail` `fork` 子进程 (`ProxyDevice`)" 架构 (`crosvm/devices/src/proxy.rs:375-411`). 主进程内除主控制循环线程 (`run_control`) 与 `N` 个 vCPU 线程 (`crosvm_vcpu{id}`) 外, 为规避同步 IPC 锁反转死锁, 被迫拆出了 `device_control`、`irq_handler_thread`、`vm_memory_handler_thread`、`pci_root` (x86_64) 以及可选的 `s2idle_wait`、`gdb`、`metrics_thread` 等多个辅助线程 (`crosvm/src/crosvm/sys/linux.rs:2474-2484`, `crosvm/src/crosvm/sys/linux.rs:2525-2533`, `crosvm/src/crosvm/sys/linux.rs:3914-3923`, `crosvm/src/crosvm/sys/linux.rs:4168-4208`).
- **核心亮点**:
  1. **`SIGRTMIN+0` 直写 `kvm_run.immediate_exit = 1` + 延迟清零**: 当 vCPU 正处于用户态 `handle_io` / `handle_mmio` 时收到挂起信号, 不会直接停靠而丢失 `complete_userspace_io`, 而是保持 `immediate_exit == 1` 自动再进一次 `KVM_RUN` 完成内核态 I/O 提交并拿到 `-EINTR` 后才进入 `'state_loop` 停靠 (`crosvm/src/crosvm/sys/linux/vcpu.rs:232-235`, `crosvm/src/crosvm/sys/linux/vcpu.rs:373-403`, `crosvm/src/crosvm/sys/linux/vcpu.rs:523-536`).
  2. **Virtio `sleep`/`wake` 队列按值归还协议**: `VirtioDevice::virtio_sleep(&mut self) -> Result<Option<BTreeMap<usize, Queue>>>` 停止 Worker 并按值将运行时 `Queue` 交回传输层 `VirtioPciDevice::sleep_state` 统一快照; `virtio_wake` 再按值移交回设备重启/恢复 Worker (`crosvm/devices/src/virtio/virtio_device.rs:66-85`, `crosvm/devices/src/virtio/virtio_device.rs:216-239`, `crosvm/devices/src/virtio/virtio_pci_device.rs:321-336`, `crosvm/devices/src/virtio/virtio_pci_device.rs:1249-1311`).
- **核心缺陷与痛点**:
  1. **无统一状态机与准入表**: 主进程不维护顶层 VM 状态枚举, 执行态分散在各 vCPU 线程局部变量 `run_mode: VmRunMode`、`device_control` 线程局部变量 `devices_state: DevicesState` 与 `Option<ClockState>` 中, 靠运行时 RPC 反查状态 (`crosvm/vm_control/src/lib.rs:1943-1967`, `crosvm/vm_control/src/lib.rs:2033-2044`).
  2. **源码实锤快照时钟丢失 Bug**: `do_snapshot` 使用 `VcpuSuspendGuard` 与 `DeviceSleepGuard` 支持对运行中 VM 直接快照, 但漏调 `vm.get_pvclock()`, 导致未先执行 `SuspendVm` 时快照写入 `pvclock = None`, 冷恢复后完全丢失 `kvmclock` (`crosvm/vm_control/src/lib.rs:2311-2321`, `crosvm/vm_control/src/lib.rs:2566-2621`).
  3. **按需 `KVM_GET_*` 破坏暂停态快照幂等性**: 即使 VM 全程处于 `--suspended`, 连续两次快照导出的 `vcpu*`、`irqchip`、`pvclock` 字节流也不一致, 测试被迫 `diff --exclude` (`crosvm/e2e_tests/tests/suspend_resume.rs:26-42`).
  4. **`Drop` 隐式刷盘与无限阻塞 + Linux 无 `SIGTERM`/`SIGINT` 优雅关机**: 块设备刷盘与子进程同步 `Shutdown` 绑在 `Drop` 中 (`crosvm/devices/device_virtio_block/src/asynchronous.rs:1099-1108`, `crosvm/devices/src/proxy.rs:655-659`), 既在线程卡死时永久挂死, 又在收到 `SIGTERM`/`SIGINT` 时因完全未注册信号处理器而直接裸退 (不刷 qcow2、不删 socket、不恢复终端模式).

---

## 1. Q1 & Q4: `VmRunMode`、`ExitState` 与控制循环请求准入/合流

### 1.1 状态空间建模 (`VmRunMode`、`DevicesState` 与构建/恢复期)

- **无交互式 `Configuring` / `Built` / `Stopped` 驻留态**:
  - CLI `crosvm run` 在 `run_vm` 中一次性将 `RunCommand` 转换为 `Config`, 随后在 `run_config -> run_kvm -> run_vm -> Arch::build_vm -> run_control` 中线性完成全部资源构建, 构建结束即进入运行或暂停态, 退出 `run_control` 即销毁资源并退出进程 (`crosvm/src/main.rs:149-178`, `crosvm/src/crosvm/sys/linux.rs:2049-2080`, `crosvm/src/crosvm/sys/linux.rs:4569-4673`).
  - **"已构建未运行首条指令 (`--suspended` / `--suspended-vcpus`)" 与 "冷恢复完成待唤醒 (`--restore` + `--suspended`)" 共享完全相同的运行期暂停表示**:
    - 在 `run_control` 启动 vCPU 线程前 (`crosvm/src/crosvm/sys/linux.rs:4010-4038`): 若 `cfg.suspended == true`, 先向 `device_control` 发 `SleepDevices` 使设备进入 `DevicesState::Sleep`, 并将初始 `run_mode` 设为 `VmRunMode::Suspending`; 若 `cfg.suspended_vcpus == true`, 仅设 `run_mode = VmRunMode::Suspending`.
    - 若 `cfg.restore_path.is_some()`, 先强制以 `VmRunMode::Suspending` 创建并屏障同步所有 vCPU 线程, 在 `vcpu_thread_barrier.wait()` 之后调用 `vm_control::do_restore` 导入快照, 最后将 vCPU 切回 `post_restore_run_mode` (若同时传了 `--suspended`, 则设备保持 `Sleep` 且 vCPU 保持 `Suspending`, 等待外部 `crosvm resume --full`) (`crosvm/src/crosvm/sys/linux.rs:4034-4038`, `crosvm/src/crosvm/sys/linux.rs:4210-4245`). 这直接印证了我们 `H1` 假设的可行性.
- **`VmRunMode` 没有独立的 `Suspended` 变体**:
  - `VmRunMode` 仅包含 4 个变体: `Running` (默认)、`Suspending`、`Exiting`、`Breakpoint` (`crosvm/vm_control/src/lib.rs:177-187`).
  - crosvm 用 `VmRunMode::Suspending` **同时充当** "正在请求 vCPU 暂停" 与 "vCPU 已在 `'state_loop` 中停靠完毕" 两种含义 (`crosvm/src/crosvm/sys/linux/vcpu.rs:264-279`, `crosvm/vm_control/src/lib.rs:1992-2004`). 主线程无法仅凭枚举值区分 "正在停" 与 "已停妥", 必须再发一次 `VcpuControl::GetStates(mpsc::Sender)` 阻塞等待所有 vCPU 线程在 `'state_loop` 内回传状态来充当运行时屏障 (`crosvm/vm_control/src/lib.rs:1943-1967`).
  - 设备睡眠态与 vCPU 状态分离, 由独立的 `device_control` 线程维护局部变量 `devices_state: DevicesState` (`Sleep` 或 `Wake`, `crosvm/vm_control/src/lib.rs:1392-1395`, `crosvm/devices/src/lib.rs:322`).

### 1.2 `ExitState` 与退出码映射

- 内部退出枚举 `ExitState` 定义在 `crosvm/src/crosvm/sys/linux.rs:1607-1614`, 包含 5 个变体: `Reset`、`Stop`、`Crash`、`GuestPanic`、`WatchdogReset`.
- 进程外壳 `CommandStatus` (`crosvm/src/main.rs:106-147`) 将其映射为退出码:
  - `ExitState::Stop -> SuccessOrVmStop = 0`
  - `ExitState::Reset -> VmReset = 32`
  - `ExitState::Crash -> VmCrash = 33`
  - `ExitState::GuestPanic -> GuestPanic = 34`
  - (CLI 参数解析错误 `InvalidArgs = 35`)
  - `ExitState::WatchdogReset -> WatchdogReset = 36`
- **注意 `--extended-status` 门控**: 若未传全局参数 `--extended-status`, `crosvm_main` 会将一切 `Ok(CommandStatus)` 折叠回 `SuccessOrVmStop (0)` (`crosvm/src/main.rs:768`, `crosvm/src/main.rs:905-911`); 任何 `Err(_)` 则经 `error_to_exit_code` 固定返回 `1` (`crosvm/src/main.rs:924-928`, `crosvm/src/sys/linux/main.rs:94-96`).

### 1.3 `run_control` 并发请求准入、交错与合流缺陷 (Q4)

- **顶层事件多路复用**: `run_control` 使用 `WaitContext` (epoll) 监听 7 类 `Token` (`crosvm/src/crosvm/sys/linux.rs:3853-3866`, `crosvm/src/crosvm/sys/linux.rs:4275-4567`):
  1. `Token::VmEvent`: 消费 `vm_evt_rdtube` 上的 `VmEventType` (`Exit`、`Reset`、`Crash`、`GuestPanic`、`DeviceCrashed`、`Panic(u8)`、`WatchdogReset`, `crosvm/src/crosvm/sys/linux.rs:4317-4361`).
  2. `Token::Suspend`: 消费 `linux.suspend_tube.1` (ACPI `S1` 写 `PM1_CONTROL` 或 `s2idle_wait` 线程发来的 `bool`), 切换全部 vCPU 为 `Suspending` 或 `Running` (`crosvm/src/crosvm/sys/linux.rs:4362-4382`).
  3. `Token::ChildSignal`: 消费 `sigchld_fd` (`SIGCHLD`) 监控沙箱设备子进程异常退出 (`crosvm/src/crosvm/sys/linux.rs:4383-4459`).
  4. `Token::VmControlServer`: `accept()` 新的外部控制连接并分配递增 `id` 注册为 `Token::VmControl { id }` (`crosvm/src/crosvm/sys/linux.rs:4460-4475`).
  5. `Token::VmControl { id }`: 处理外部客户端或设备内部发来的 `TaggedControlTube` (`Vm`、`Device`、`VmMsync`、`Fs`) (`crosvm/src/crosvm/sys/linux.rs:3598-3673`, `crosvm/src/crosvm/sys/linux.rs:4476-4532`).
  6. `Token::BalloonTube` 与 `Token::RegisteredEvent`: 异步转发气球统计响应与订阅事件 (`crosvm/src/crosvm/sys/linux.rs:4290-4316`, `crosvm/src/crosvm/sys/linux.rs:4534-4551`).
- **串行阻塞模型的死锁史与线程拆分补丁**:
  - 除 `--force-s2idle` 下的 `SuspendVcpus` 与 `BalloonCommand` 外, `VmRequest::execute` 在 `run_control` 主线程上**同步阻塞执行** (`crosvm/vm_control/src/lib.rs:2096-2548`). 例如 `SuspendVm` 和 `Snapshot` 会在主线程内同步阻塞等待全部 vCPU 的 `mpsc` 回复、`device_control_tube.recv()` 以及 `irq_handler_control.recv()`.
  - 这导致一旦被等待的 vCPU 或设备线程反向请求 `run_control` 服务或争抢同一把 `Mutex`, 立即形成环路死锁. crosvm 源码中留下了多处死锁补丁注释:
    - PCI 热插拔锁反转死锁 -> 被迫新建 `pci_root` 线程专门持 `PciRoot` 锁 (`crosvm/src/crosvm/sys/linux.rs:2525-2533`).
    - Split IRQChip IOAPIC 锁与 `AddMsiRoute` 死锁 -> 被迫将 IRQ 处理拆到 `irq_handler_thread`, 并在 `KvmSplitIrqChip` 中引入 `ioapic.try_lock()` + `delayed_ioapic_irq_events` 延迟队列 (`crosvm/devices/src/irqchip/kvm/x86_64.rs:247-255`, `crosvm/devices/src/irqchip/kvm/x86_64.rs:715-747`).
    - 动态内存映射与 `ioeventfd` 注册 -> 被迫拆到独立 `vm_memory_handler_thread` (`crosvm/src/crosvm/sys/linux.rs:4188-4208`, `crosvm/src/crosvm/sys/linux.rs:4923-5049`), 否则设备在 `restore` / `reset` 中注册或注销 `ioeventfd` 会与等待 `device_control_tube` 的主线程死锁.
- **缺乏统一准入表与抢占合流 (`Confluence`) 造成的竞态**:
  1. **`--force-s2idle` 异步等待期无准入保护**: `SuspendVcpus` 在 `force_s2idle` 模式下不在 `VmRequest::execute` 中停 vCPU, 而是克隆客户端 `SendTube` 并派生 `s2idle_wait` 线程: 注入 `slpbtn_evt()` 后在 `guest_suspended_cvar` 上等待最多 15 秒 (超时仅打 `warn!` 仍强行继续写 `suspend_tube` 挂起 vCPU 并向客户端回 `VmResponse::Ok`!) (`crosvm/src/crosvm/sys/linux.rs:3006-3044`, `crosvm/src/crosvm/sys/linux.rs:3423-3447`). 在这 15 秒窗口内, `run_control` 完全不知道自己处于 "等待 guest s2idle" 中, 任意并发 `ResumeVcpus`、`SuspendVm`、`Snapshot`、`Exit` 均可无阻碍重入交错!
  2. **零散的 `if` 准入检查**: 全仓无统一 `(State, VmRequest)` 准入表. 仅有 `ResumeVcpus` 临时向 `device_control` 查询 `GetDevicesState`, 若为 `DevicesState::Sleep` 则报错提示改用 `crosvm resume --full` (`crosvm/vm_control/src/lib.rs:2173-2192`); 但反过来在 `DevicesState::Sleep` (已 `SuspendVm`) 状态下发 `SuspendVcpus`, 在无 `--pvclock` 时静默返回 `Ok`, 在启用 `--pvclock` 时则会向已停止 worker 线程的 `PvClock` 设备同步发 `PvClockCommand::Suspend` 并 `tube.recv()`, **直接永久死锁主控制循环** (`crosvm/src/crosvm/sys/linux.rs:3056-3061`, `crosvm/src/crosvm/sys/linux.rs:3450-3464`, `crosvm/devices/src/virtio/pvclock.rs:957-978`)!
  3. **vCPU 主动退出与 `Suspend` / `Snapshot` 并发碰撞的状态撕裂**: 若某核恰在主线程进入 `SuspendVcpus` / `SuspendVm` / `do_snapshot` 时命中 `SystemEventShutdown` 或 `SystemEventReset`, 该 vCPU 线程退出并释放 `from_main_tube` (`crosvm/src/crosvm/sys/linux/vcpu.rs:636-675`). 主线程 `kick_all_vcpus` 忽略 `tube.send` 错误后进入 `get_vcpu_state`, 其余存活 vCPU 已被切入 `VmRunMode::Suspending`, 而死掉的 vCPU 导致 `recv_chan.recv()` 少收一条而 `Err(RecvError)` 报错返回 `EIO` (`crosvm/vm_control/src/lib.rs:1950-1957`, `crosvm/vm_control/src/lib.rs:1992-2001`), 甚至若读到 `VmRunMode::Exiting` 会直接 `panic!("Attempt to snapshot while exiting.")` (`crosvm/vm_control/src/lib.rs:1959-1961`).

---

## 2. Q2: vCPU 静止同步、`immediate_exit` 慢路径收敛与设备 `sleep`/`wake` 所有权移交

### 2.1 `vcpu_loop`、`immediate_exit` 与在途 PIO/MMIO 的精确收敛协议

追踪 `crosvm/src/crosvm/sys/linux/vcpu.rs:187-542` 与 `crosvm/hypervisor/src/kvm/mod.rs:1013-1244`:

1. **主线程发起踢停 (`kick_all_vcpus`, `vcpu.rs:683-695`)**:
   - 严格按顺序执行三步: (a) 先 `tube.send(message.clone())` 将 `VcpuControl` 推入标准库 `mpsc` 通道; (b) 再 `handle.kill(SIGRTMIN() + 0)` 向目标 vCPU 线程发实时信号; (c) 最后调 `irq_chip.kick_halted_vcpus()` (对 KVM 内核态/Split IRQChip 为空操作, 因 `HLT` 阻塞在内核 `KVM_RUN` 中, 由信号直接打断).
2. **信号处理器直写 `kvm_run` 共享页 (`vcpu.rs:165-205`, `kvm/mod.rs:1013-1026`)**:
   - 每个 vCPU 线程启动后将 `VcpuSignalHandle` (`run_mmap: Arc<MemoryMapping>`) 存入 `thread_local!(static VCPU_THREAD)`.
   - `SIGRTMIN+0` 信号处理器 `handle_signal` 只做一件事: `(*run).immediate_exit = 1`.
3. **两类位置的精确收敛路径 (为何不会丢失半截 PIO/MMIO!)**:
   - **情形 A: 信号到达时 vCPU 正在内核 `ioctl(KVM_RUN)` 中 (含运行 guest 指令或内核态 LAPIC `HLT`)**:
     - `KVM_RUN` 被信号打断返回 `-EINTR` (若信号恰在进入内核前到达, 内核入口检查 `immediate_exit == 1` 也会立即返回 `-EINTR`).
     - `vcpu.run()` 命中 `libc::EINTR => interrupted_by_signal = true` (`crosvm/src/crosvm/sys/linux/vcpu.rs:523-525`), 随后在 `vcpu.rs:534-536` 执行 `vcpu.set_immediate_exit(false)` 将 `immediate_exit` 清零.
     - 回到外层循环顶部 `vcpu.rs:232`: `if interrupted_by_signal || run_mode != VmRunMode::Running` 为真, 进入 `'state_loop`.
   - **情形 B: 信号到达时 `vcpu.run()` 已经返回 `Ok(VcpuExit::Io)` 或 `Ok(VcpuExit::Mmio)`, vCPU 线程正在用户态执行 `handle_io` / `handle_mmio` (`vcpu.rs:375-403`)**:
     - 此时 Linux x86 KVM 对 PIO/MMIO **读操作**已在内核注册了 `vcpu->arch.complete_userspace_io` 回调, 尚未把 `kvm_run` 缓冲区里的读出值写回 guest 通用寄存器或推进 `RIP`.
     - 信号在用户态触发 `handle_signal`, 把 `(*run).immediate_exit` 置为 `1`.
     - 用户态 `io_bus.read/write` 或 `mmio_bus.read/write` 正常执行完毕并将结果填入 `kvm_run` 共享页 (`crosvm/hypervisor/src/kvm/mod.rs:1171-1244`).
     - **关键精妙点**: 此时局部变量 `interrupted_by_signal` **仍然是 `false`**! 因此:
       1. `vcpu.rs:534` 的 `if interrupted_by_signal { vcpu.set_immediate_exit(false); }` **不会执行**, `(*run).immediate_exit` **保持为 `1`**!
       2. 循环回到顶部 `vcpu.rs:232`, `interrupted_by_signal` (`false`) 与 `run_mode != VmRunMode::Running` (`false`) 均为假, **暂不进入 `'state_loop`**, 而是直接走到 `vcpu.rs:374` **带着 `immediate_exit == 1` 再次调用 `ioctl(KVM_RUN)`**!
       3. Linux KVM `kvm_arch_vcpu_ioctl_run` 入口**先执行 `complete_userspace_io`** 把刚填好的 PIO/MMIO 数据提交进 guest 寄存器并推进指令边界, 紧接着检查 `kvm_run->immediate_exit == 1` (不进入 guest 态!) 立即返回 `-EINTR`! (甚至若遇到跨页拆分 MMIO 或多段 I/O 使 `complete_userspace_io` 要求继续退回用户态处理下一段, `KVM_RUN` 会返回 `0` 并携带下一段 `KVM_EXIT_MMIO`/`KVM_EXIT_IO`, `immediate_exit` 仍保持 `1`, 直到整条指令的所有分段全部完成后收到 `-EINTR`!)
       4. 收到 `-EINTR` 后 `interrupted_by_signal` 变为 `true`, 清零 `immediate_exit`, 下一轮进入 `'state_loop`!
4. **`'state_loop` 停靠与确认握手 (`vcpu.rs:233-354`)**:
   - 进入 `'state_loop` 后批量排空 `from_main_tube`: 处理 `VcpuControl::RunState(VmRunMode::Suspending)` 时调用 `vcpu.on_suspend()` (`KVM_KVMCLOCK_CTRL`), 处理紧随其后的 `VcpuControl::GetStates(response_chan)` 时回传当前 `run_mode`, 并因 `run_mode != VmRunMode::Running` (`vcpu.rs:350`) 留在 `'state_loop` 内阻塞于 `from_main_tube.recv()` (`vcpu.rs:244`).
   - 因为 `GetStates` 在同一 FIFO `mpsc` 通道中排在 `RunState(Suspending)` 之后, 且只有在慢路径 `complete_userspace_io` + `-EINTR` 收敛完成后 vCPU 才会进入 `'state_loop` 读取通道, 所以当主线程 `get_vcpu_state` 收齐全部 `vcpu_num` 个 `VmRunMode::Suspending` 回复时, **所有 vCPU 必然已完成在途慢路径 I/O 提交且不再进入 `KVM_RUN`**.

### 2.2 `Bus::sleep_devices` / `wake_devices` 与两层 Virtio 队列所有权移交

1. **总线层与 `device_control` 线程 (`crosvm/devices/src/lib.rs:237-423`, `crosvm/devices/src/bus.rs:448-525`)**:
   - 同一设备可能注册多段地址区间 (如 `virtio-gpu` 或多端口 PIO 设备), `Bus::unique_devices()` 通过 `Arc::as_ptr` 指针集合去重 (`crosvm/devices/src/bus.rs:448-459`).
   - `sleep_buses(&[&*io_bus, &*mmio_bus])` 依次对 `io_bus`、`mmio_bus` 上的唯一设备加锁调用 `Suspendable::sleep()` (或 `BusDeviceSync::sleep_sync()`). 对沙箱子进程设备, `ProxyDevice::sleep()` 通过同步 `Tube` 发送 `Command::Sleep` 并阻塞等待子进程返回 `CommandResult::SleepResult` (`crosvm/devices/src/proxy.rs:300-303`, `crosvm/devices/src/proxy.rs:632-641`).
   - **部分睡眠失败回滚与唤醒失败 Panic**:
     - 若第 `K` 个设备 `sleep()` 返回 `Err`, `handle_command_tube` 会立即调用 `wake_buses(buses)` 将前 `K-1` 个已睡设备唤醒回滚, 再向主线程返回 `VmResponse::ErrString` (`crosvm/devices/src/lib.rs:334-347`). 这要求 `Suspendable::wake()` 必须是**幂等的** (对未睡设备空操作).
     - 若 `wake_buses` 中任何设备唤醒失败, crosvm 认为状态已不可恢复, 直接 `.expect("VM panicked to avoid unexpected behavior")` (同样 `DeviceSleepGuard::drop` 唤醒失败也直接 `panic!`) (`crosvm/devices/src/lib.rs:268-281`, `crosvm/vm_control/src/lib.rs:2063-2078`).

2. **Virtio 传输层与设备层职责切分 (`VirtioPciDevice` vs `VirtioDevice`)**:
   - **传输层 `VirtioPciDevice` 负责幂等性、队列保管与 `ioeventfd`/`Interrupt` 管理** (`crosvm/devices/src/virtio/virtio_pci_device.rs:321-336`, `crosvm/devices/src/virtio/virtio_pci_device.rs:1249-1345`):
     - 字段 `sleep_state: Option<SleepState>` 为 `None` 表示清醒; `Some(SleepState::Inactive)` 表示未激活态入睡; `Some(SleepState::Active { activated_queues: BTreeMap<usize, Queue> })` 表示已激活态入睡并接管了设备归还的 `Queue` 实例.
     - `VirtioPciDevice::sleep()` 先判断 `if self.sleep_state.is_some() { return Ok(()); }` 提供幂等保护, 再调非幂等的 `self.device.virtio_sleep()?`:
       - 若返回 `Some(queues)`, 校验 `anyhow::ensure!(self.device_activated, ...)` 并存入 `SleepState::Active { activated_queues: queues }`;
       - 若返回 `None`, 校验 `anyhow::ensure!(!self.device_activated, ...)` 并存入 `SleepState::Inactive`.
     - `VirtioPciDevice::snapshot()` 在 `SleepState::Active` 下直接对 `activated_queues` 中每个 `Queue` 调用 `queue.snapshot()?` (保存 `size`、`ready`、描述符环 GPA 以及 `next_avail`/`next_used` 索引等纯数据), 连同 PCI 配置空间、MSI-X 表、`VirtioPciCommonConfig` 与 `self.device.virtio_snapshot()?` 一起打包为 `VirtioPciDeviceSnapshot` (`crosvm/devices/src/virtio/virtio_pci_device.rs:1313-1345`).
     - `VirtioPciDevice::wake()` 执行 `self.sleep_state.take()`: 若为 `Active { activated_queues }`, 将 `Some((self.mem.clone(), self.interrupt.clone().unwrap(), activated_queues))` **按值移交**给 `self.device.virtio_wake(...)`; 若为 `Inactive`, 传 `None` (`crosvm/devices/src/virtio/virtio_pci_device.rs:1280-1311`).

3. **设备内部 Worker 的两种所有权移交实现模式**:
   - **模式 A: 线程退出 + `WorkerThread<T>::stop()` 按值返回 (代表: `Rng`、`PvClock` 等同步/poll 设备)**:
     - `base::WorkerThread<T>` 封装了 `(Event, JoinHandle<T>)`, 其 `pub fn stop(mut self) -> T` 触发 `stop_event`, `join()` 线程并**按值返回线程闭包的返回值 `T`** (`crosvm/base/src/worker_thread.rs:16-68`).
     - 例如 `Rng` 持有 `worker_thread: Option<WorkerThread<Worker>>`, 其中 `Worker { queue: Queue }`; `virtio_sleep` 执行 `let worker = self.worker_thread.take()?.stop(); Ok(Some(BTreeMap::from([(0, worker.queue)])))`; `virtio_wake` 直接调 `self.activate(mem, interrupt, queues)` 重新 spawn 线程 (`crosvm/devices/device_virtio_rng/src/lib.rs:37-40`, `crosvm/devices/device_virtio_rng/src/lib.rs:153-169`).
     - `PvClock` 更具代表性 (`Idle` / `Stub` / `Main` 三态 Worker): 未激活时运行 `Stub` 线程响应主机 `PvClockCommand::DeviceInactive`; `activate` 时停 `Stub` 启 `Main` 线程; `virtio_sleep` 时无论是 `Main` 还是 `Stub` 都调 `.stop()` 退出线程, 把 `suspend_tube` 收回 `PvClockWorkerState::Idle(suspend_tube)`, 把 `PvClockWorker` 状态存入 `self.state.paused_main_worker`, 并按值返回 `set_pvclock_page_queue`; `virtio_wake` 时若传了 `Some(queues)` 则恢复 `Main` 线程, 若传 `None` (未激活态) 则恢复 `Stub` 线程 (`crosvm/devices/src/virtio/pvclock.rs:957-1005`).
   - **模式 B: Worker 线程与异步 `Executor` 常驻 + 停止队列 Task 并通过 `oneshot` 按值归还 `Queue` (代表: `BlockAsync`)**:
     - 在 `crosvm/devices/device_virtio_block/src/asynchronous.rs:657-661` 中明确注释: Windows IOCP 下 `AsyncDisk` 一旦绑定到 `Executor` 便无法退回普通 `DiskFile`, 因此 `BlockAsync` 的 `WorkerThread<()>` 一旦启动直到 `BlockAsync` `Drop` 前永不退出.
     - 每个激活队列在 `Executor` 内运行一个 `handle_queue(..., queue: Queue, ..., stop_rx) -> Queue` 异步任务 (`asynchronous.rs:305-368`).
     - **`virtio_sleep` (`asynchronous.rs:1135-1157`, `1224-1241`)**: 对 `self.activated_queues` 中每个队列发送 `WorkerCmd::StopQueue { index, response_tx }`. `handle_queue` 使用 `futures::select_biased!` 将 `stop_rx` 置于 `evt_future` 之前 (防止 guest 狂敲门铃饿死停止请求), 收到信号后执行 **`background_tasks.collect::<()>().await` 排空所有已从环上 pop 出来的在途异步块 I/O**, 冲刷 `irq_coalescer` 中断, 然后执行 `return queue.into_inner()` 将 `Queue` 按值经 `oneshot` 通道归还给 `BlockAsync::virtio_sleep` (`asynchronous.rs:332-348`, `585-613`). 当最后一个队列停止时, Worker 主动清空 `*control_interrupt.borrow_mut() = None` 释放 `Interrupt` 引用 (`asynchronous.rs:606-608`), 最后执行一次 `WorkerCmd::FlushDisk` 刷盘并返回 `Ok(Some(queues))`.
     - **对比 `VirtioDevice::reset` (`asynchronous.rs:616-623`, `1212-1222`)**: 设备级 `reset()` 发送的是 `WorkerCmd::AbortQueues`, 直接 `queue_handlers.clear()` 丢弃任务而不排空也不回收 `Queue`, `VirtioPciDevice` 侧随之注销 `ioeventfd`、停 `interrupt_resample_worker` 并将 `device_activated` 置 `false` (`crosvm/devices/src/virtio/virtio_pci_device.rs:1006-1029`).

4. **关键边界条件与顺序不变量**:
   - **严格对称顺序**: 挂起/快照时**必须先停妥全部 vCPU, 再 `SleepDevices`**; 唤醒时**必须先 `WakeDevices`, 再放行 vCPU `Running`** (`crosvm/vm_control/src/lib.rs:2298-2384`, `crosvm/vm_control/src/lib.rs:2566-2568`). 原因: `VirtioPciDevice::sleep()` 期间并**不注销**内核 `ioeventfd`, 且 `ProxyDevice` 一旦在睡眠/重配等过程中阻塞或队列被移出 Worker, 若 vCPU 仍在跑并访问 MMIO 或敲 `ioeventfd`, 会破坏已快照的环状态.
   - **设备未激活或刚被 Guest Reset 后的睡眠**: `device_activated == false`, `virtio_sleep` 返回 `Ok(None)`, 传输层记录 `SleepState::Inactive`, `virtio_wake(None)` 不会错误激活队列 (`crosvm/devices/src/virtio/virtio_pci_device.rs:1267-1292`).
   - **冷恢复时的限制与防饥饿主动敲门铃**: `VirtioPciDevice::restore()` 显式拒绝在已激活设备上热恢复 (`ensure!(!self.device_activated, "tried to restore after virtio device activated. not supported yet")`, `virtio_pci_device.rs:1351-1354`, `1400-1408`), 仅支持新进程冷恢复 (`SleepState::Inactive -> Restore -> SleepState::Active -> Wake`). 恢复激活队列并重新向内核注册 `ioeventfd` 后, **`VirtioPciDevice::restore` 会对所有 `queue_evts` 显式调用一次 `.event.signal()`** (`virtio_pci_device.rs:1468-1479`), 防止快照时尚未排空的可用描述符在恢复后因 guest 不再二次写 notify 而永久停滞!
   - **`vmm-swap` 的 `SIGSTOP` 妥协**: 由于仍有部分非 Virtio / 复杂设备未实现 `Suspendable::sleep()`, `SwapCommand::Enable` 在用 `VcpuSuspendGuard` 停妥 vCPU 后, 对沙箱子进程树 (`/proc/<pid>/task/<pid>/children`) 暴力发送 `SIGSTOP` 并轮询 `/proc/<pid>/task/*/stat` 等待状态变为 `'T'`, 退出作用域时发 `SIGCONT` (`crosvm/vm_control/src/lib.rs:2213-2229`, `crosvm/swap/src/processes.rs:23-92`, `crosvm/swap/src/processes.rs:151-170`), 同时主循环 `Token::ChildSignal` 特判忽略 `CLD_STOPPED` / `CLD_CONTINUED` (`crosvm/src/crosvm/sys/linux.rs:4397-4403`).

---

## 3. Q3: `SuspendVcpus` vs `SuspendVm` vs `Snapshot`、时钟与 IRQChip/定时器连续性

### 3.1 三种操作的能力矩阵对比

| 维度 | `VmRequest::SuspendVcpus` / `ResumeVcpus` | `VmRequest::SuspendVm` / `ResumeVm` (`--full`) | `VmRequest::Snapshot` (`do_snapshot`) |
| :--- | :--- | :--- | :--- |
| **vCPU 停靠** | 是 (`Suspending` + `get_vcpu_state`; `force_s2idle` 下改由 `s2idle_wait` 线程注入睡眠键等待 15s) | 是 (`Suspending` + `get_vcpu_state`, 忽略 `force_s2idle`) | 是 (`VcpuSuspendGuard`, 结束时按 `saved_run_mode` 自动回滚) |
| **`KVM_KVMCLOCK_CTRL`** | 是 (每个 vCPU 进 `Suspending` 时调 `vcpu.on_suspend()`) | 是 (同左) | 是 (若原为 `Running`, 进入 `Suspending` 时触发) |
| **设备 `SleepDevices`** | **否** (设备与 Worker 继续运行; `ResumeVcpus` 拒绝在设备 `Sleep` 时执行) | **是** (`SleepDevices` / `WakeDevices`) | **是** (`DeviceSleepGuard`, 结束时若原为 `Wake` 自动唤醒) |
| **`KVM_GET_CLOCK` / `SET_CLOCK`** | **否** (内核 `kvmclock` 继续走字!) | **是** (停 vCPU 后立即 `get_pvclock()` 存入 `suspended_pvclock_state`; 唤醒设备后、启 vCPU 前 `set_pvclock()`) | **仅写出 `suspended_pvclock_state` 当前值 (存在未调 `get_pvclock` 的 Bug!)** |
| **`virtio-pvclock` IPC** | **是** (非 `force_s2idle` 下发 `PvClockCommand::Suspend` / `Resume` 补偿挂起时长) | **否** (`PvClock` 设备自身已随 `SleepDevices` 停止 Worker 线程) | **否** (序列化 `PvClockState` 内部状态) |
| **ACPI `resume_imminent`** | 是 (`kick_all_vcpus(Running)` 前置位 `PM1` `WAK_STS`) | 是 (同左) | 是 (若守卫回滚到 `Running` 则触发) |
| **IRQ 冲刷 + 状态落盘** | 否 | 否 | 是 (循环冲刷 `irq_handler_thread` -> 存 `pvclock`、vCPU、IRQChip、RAM、Devices) |

证据: `crosvm/vm_control/src/lib.rs:2155-2206`, `crosvm/vm_control/src/lib.rs:2296-2384`, `crosvm/vm_control/src/lib.rs:2552-2703`, `crosvm/src/crosvm/sys/linux.rs:3362-3392`, `crosvm/src/crosvm/sys/linux.rs:3423-3465`, `crosvm/devices/src/acpi.rs:678-682`.

### 3.2 `kvmclock`、`virtio-pvclock`、TSC、LAPIC 与 PIT 的精确处理

1. **防 Guest Soft-Lockup (`KVM_KVMCLOCK_CTRL`)**:
   - 每当 vCPU 线程在 `'state_loop` 中收到 `VcpuControl::RunState(VmRunMode::Suspending)`, 调用 `KvmVcpu::on_suspend()` 执行 `ioctl(vcpu, KVM_KVMCLOCK_CTRL)` (忽略未上线核可能返回的 `EINVAL`), 由 KVM 向 guest `pvclock_vcpu_time_info` 置位 `PVCLOCK_GUEST_STOPPED`, 避免 guest 恢复后 watchdog 误判 soft-lockup (`crosvm/src/crosvm/sys/linux/vcpu.rs:268-275`, `crosvm/hypervisor/src/kvm/mod.rs:1063-1081`).
2. **内核 `kvmclock` 冻结与恢复 (`KVM_GET_CLOCK` / `KVM_SET_CLOCK`)**:
   - `KvmVm::get_pvclock_arch` 调 `KVM_GET_CLOCK` 仅提取 `clock_data.clock` (`u64` 纳秒计数) 存入 `ClockState { clock }`; `set_pvclock_arch` 构造 `kvm_clock_data { clock: state.clock, ..Default::default() }` (**显式将 `flags` 清零, 不传 `KVM_CLOCK_REALTIME` 等标志**) 调 `KVM_SET_CLOCK` (`crosvm/hypervisor/src/kvm/x86_64.rs:232-258`, `crosvm/hypervisor/src/kvm/x86_64.rs:1303-1318`).
   - 如 `VmRequest::execute` 文档注释所述 (`crosvm/vm_control/src/lib.rs:2088-2095`): 即使 vCPU 全部停止, KVM 内核的 `kvmclock` 依然随宿主机单调时钟继续走字, 因此 `SuspendVm` 必须在 vCPU 停稳后**立刻** `get_pvclock()` 缓存在 `suspended_pvclock_state`, 并在 `ResumeVm` (或冷恢复 `do_restore` 结束) 唤醒设备之后、启动 vCPU 之前**最后一刻** `set_pvclock()` 回写, 把整个挂起与设备唤醒耗时从 `kvmclock` 中抹除 (`crosvm/vm_control/src/lib.rs:2310-2321`, `crosvm/vm_control/src/lib.rs:2372-2383`, `crosvm/src/crosvm/sys/linux.rs:4230-4244`).
   - **源码实锤 Bug**: `do_snapshot` (`crosvm/vm_control/src/lib.rs:2566-2621`) 虽然用 `VcpuSuspendGuard` 和 `DeviceSleepGuard` 支持在不调 `SuspendVm` 的情况下对 `Running` VM 直接拍快照, 但**完全漏掉了 `if suspended_pvclock_state.is_none() { ... vm.get_pvclock() ... }`**, 直接把 `None` 写进了 `"pvclock"` 快照分片! 结果: (a) 若用户未先执行 `crosvm suspend --full` 就执行 `crosvm snapshot take`, 冷恢复时 `suspended_pvclock_state` 为 `None`, 根本不会调 `KVM_SET_CLOCK`, `kvmclock` 从新 VM 的 `0` 重新计时; (b) 原 VM 在 `do_snapshot` 写盘期间流失的数秒物理时间也未回写补偿. (crosvm 自带 `e2e_tests/tests/suspend_resume.rs:91-97` 因每次拍快照前都先调了 `vm.suspend_full()`, 掩盖了此 Bug!)
3. **`virtio-pvclock` 设备 (面向 `SuspendVcpus` / 主机 S3 休眠补偿)**:
   - 当仅执行 `SuspendVcpus` (未调 `KVM_GET_CLOCK`) 或宿主机自身进 S3 导致 TSC 重置时, 可选设备 `virtio-pvclock` 在 `PvClockCommand::Suspend` 时记录 `(Utc::now(), _rdtsc())`, 在 `PvClockCommand::Resume` 时用 seqlock 更新共享内存页中的 `tsc_suspended_delta` 与 `PVCLOCK_GUEST_STOPPED`, 并累加 `total_suspend_ns` 触发 `signal_config_changed()` 通知 guest 补偿 `CLOCK_BOOTTIME` (`crosvm/devices/src/virtio/pvclock.rs:553-660`, `crosvm/devices/src/virtio/pvclock.rs:857-879`).
4. **TSC 与 MSR 恢复**:
   - `VcpuX86_64::snapshot()` 保存 `regs`、`sregs`、`debug_regs`、`xcrs`、`msrs` (`KVM_GET_MSRS`, **包含 `MSR_IA32_TSC` 与 `MSR_IA32_TSC_DEADLINE` 等**)、`xsave`、`hypervisor_data` (`KVM_GET_VCPU_EVENTS` + `KVM_GET_NESTED_STATE`) 以及估算的 `tsc_offset` (`crosvm/hypervisor/src/x86_64.rs:178-194`, `crosvm/hypervisor/src/x86_64.rs:239-251`, `crosvm/hypervisor/src/kvm/x86_64.rs:830-885`).
   - 在 KVM 下, `KvmVcpu::restore_timekeeping` 是**空操作** (`crosvm/hypervisor/src/kvm/x86_64.rs:1156-1159`), guest TSC 完全靠 `VcpuX86_64::restore` 遍历 `snapshot.msrs` 逐项 `set_msr` 写入 `MSR_IA32_TSC` 来恢复 (`host_tsc_reference_moment` 仅供非 KVM hypervisor 如 WHPX 使用). 注意: 逐核在不同时刻调 `set_msr(MSR_IA32_TSC, val)` 依赖内核 KVM 自身的 TSC 同步匹配启发式, 而非显式写 `KVM_VCPU_TSC_CTRL` (`KVM_VCPU_TSC_OFFSET`).
5. **IRQChip 冲刷顺序、Intel APICv 内核 Bug 绕过与 PIT**:
   - **快照前多轮 IRQ 排空**: `do_snapshot` 在停妥 vCPU 和设备后, 循环向 `irq_handler_thread` 发送 `IrqHandlerRequest::WakeAndNotifyIteration`, 直到某轮 `tokens_serviced == 0` 才停止 (`crosvm/vm_control/src/lib.rs:2569-2616`). 注释明确指出: Split IRQChip 下传统中断需第 1 轮送达用户态 IOAPIC 转化为底层 MSI、第 2 轮送达中断控制器, 因此必须迭代至 0 事件以确保无悬空 eventfd 脉冲遗漏在快照之外.
   - **恢复偏序 (`do_restore`, `vm_control/src/lib.rs:2727-2820`)**: `pvclock` 读入缓存 -> **先恢复 `IrqChip`** (`PIT2` -> 主从 `PIC` -> `IOAPIC` -> `GSI routes` + `APIC_BASE` + `sregs.interrupt_bitmap` -> `LAPIC` -> `MPState`, `crosvm/devices/src/irqchip/x86_64.rs:90-138`) -> **再恢复 `vCPU`** (`regs` -> `sregs` [注意覆盖了 `IrqChip` 刚写的 `sregs`!] -> `debug_regs` -> `xcrs` -> `msrs` -> `xsave` -> `vcpu_events` -> `nested_state`, `crosvm/hypervisor/src/x86_64.rs:253-307`) -> 恢复 `GuestMemory` -> 恢复 `Devices` -> 调 `RefreshIrqEventTokens`. (注: `hypervisor/src/kvm/x86_64.rs:1232-1234` 留下注释承认 `IrqChip` 通过 `GET/SET_SREGS` 改 `interrupt_bitmap` 与 `Vcpu` 恢复 `sregs` 存在职责重叠风险).
   - **Intel APICv `KVM_SET_LAPIC` 丢中断绕过**: 在 Linux 4.11 至 6.5.11 的 Intel APICv 宿主机上, `KVM_SET_LAPIC` 会清空硬件 Posted Interrupt Request (PIR) 描述符, 导致快照前已挂在 LAPIC IRR 中的待注入向量在恢复后丢失! crosvm 在 `set_lapic_and_restore_irr` 中调完 `KVM_SET_LAPIC` 后扫描 `LapicState` 中所有 `vec >= 32` 的 pending IRR 位, 逐个通过 `KVM_SIGNAL_MSI` 向对应 `0xFEE0_0000 | (apic_id << 12)` 重新发一遍 MSI (在新内核上幂等) (`crosvm/devices/src/irqchip/kvm/x86_64.rs:80-101`, `crosvm/hypervisor/src/kvm/x86_64.rs:260-270`). **这是我们 M1/L2 试验台必须关注的真实 KVM 坑!**
   - **PIT 差异**: `KvmKernelIrqChip` 使用内核 `KVM_CREATE_PIT2`, 快照/恢复直接调 `KVM_GET_PIT2` / `KVM_SET_PIT2` (`crosvm/hypervisor/src/kvm/x86_64.rs:369-414`); 而默认 x86_64 常走的 `KvmSplitIrqChip` 使用用户态 `devices::Pit` (独立 `WorkerThread` + `timerfd`), 其 `Suspendable::sleep()` 停掉计时线程, 但 **`Pit::snapshot()` / `restore()` 竟是空实现 `()`** (注释称假定 x86 仅在极早期引导用 PIT, 快照期可忽略, `crosvm/devices/src/pit.rs:355-383`)!
   - **按需 `KVM_GET_*` 非幂等实证**: 如 `crosvm/e2e_tests/tests/suspend_resume.rs:26-42` 所示, 对已恢复但从未启动 (`--restore ... --suspended`) 的静止 VM 再拍一次快照, `vcpu*` (因 `get_tsc_offset` 读实时 `_rdtsc()` 与 `MSR_IA32_TSC`)、`irqchip` (内核 LAPIC/PIT 内部计时字段随宿主物理时间推进) 与 `pvclock` 均会发生字节变化. 这有力支持我们在进入 `Paused` 时一次性提取纯数据 `FrozenKvmState`, 使 `export_snapshot(&PausedGuest)` 真正零 ioctl 且字节级幂等!

---

## 4. Q5 & Q6: 复位边界、停机析构序、`ExitFacts`、`Drop` 刷盘与悬挂执行体处理

### 4.1 Q6: 无原地重启循环 (`ExitState::Reset` 直接退出进程)

- **Guest 复位触发源**:
  1. `KVM_EXIT_SYSTEM_EVENT` (`KVM_SYSTEM_EVENT_RESET`) -> `vcpu_loop` 返回 `ExitState::Reset` -> 向 `vm_evt_wrtube` 发 `VmEventType::Reset` (`crosvm/hypervisor/src/kvm/mod.rs:1156`, `crosvm/src/crosvm/sys/linux/vcpu.rs:477-480`, `crosvm/src/crosvm/sys/linux/vcpu.rs:664`).
  2. PCI 配置端口 `0xcf9` 写入含 `PCI_RESET_CPU_BIT (0x04)` -> `PciConfigIo::write` 向 `reset_evt_wrtube` (即 `vm_evt_wrtube` 克隆) 发 `VmEventType::Reset` (`crosvm/devices/src/pci/pci_root.rs:728-734`, `crosvm/x86_64/src/lib.rs:1301-1302`).
  3. `i8042` 端口 `0x64` 写入 `0xfe` -> `I8042Device::write` 向 `reset_evt_wrtube` 发 `VmEventType::Reset` (`crosvm/devices/src/i8042.rs:50-57`).
  4. 虚拟看门狗超时 `vmwdt` -> 发 `VmEventType::WatchdogReset` -> `ExitState::WatchdogReset` (`crosvm/devices/src/vmwdt.rs:262`, `crosvm/src/crosvm/sys/linux.rs:4346-4349`).
  5. **特例 (x86 Triple Fault)**: `KVM_EXIT_SHUTDOWN` 在 `vcpu.rs:422-466` 中打印完 `regs`/`sregs` 后返回的是 **`ExitState::Stop`** (正常关机退出码 0), 而非 `Reset` 或 `Crash`!
  6. **无外部 Reset API**: `VmRequest` 中不存在 `Reset` 控制命令 (`crosvm/vm_control/src/lib.rs:1752-1827`).
- **无进程内重启循环的根本原因**: `run_control` 收到 `VmEventType::Reset` 后仅记录 `exit_state = ExitState::Reset` 并 `break 'wait`, 执行全量销毁后以退出码 `32` (`--extended-status` 下) 退出进程, 交由上层编排守护进程 (如 ChromeOS `concierge`) 重新拉起新进程 (`crosvm/src/crosvm/sys/linux.rs:4325-4328`, `crosvm/src/crosvm/sys/linux.rs:4359`, `crosvm/src/main.rs:113`, `crosvm/src/main.rs:141`). 因为 crosvm 启动期已在各沙箱子进程中 `pivot_root` + 安装 seccomp, 且主进程已调用 `drop_capabilities()`, 进程在权限上已不可逆, 无法在原进程内重建 VM.

### 4.2 Q5: 停机收敛序、`Drop` 副作用与悬挂线程/进程处理

1. **正常停机 10 步析构序 (`crosvm/src/crosvm/sys/linux.rs:4569-4673`, `crosvm/src/crosvm/sys/linux.rs:1940-1943`)**:
   - (1) `kick_all_vcpus(..., VcpuControl::RunState(VmRunMode::Exiting))`;
   - (2) 逐个无超时 `handle.join()` 等待全部 vCPU 线程退出, 随后注销 `SIGRTMIN+0` 处理器 (`linux.rs:4574-4583`);
   - (3) `drop(swap_controller)` 停止 swap monitor 子进程 (`linux.rs:4587`);
   - (4) 发送 `PciRootCommand::Kill` 并 `join()` `pci_root` 线程 (`linux.rs:4592-4595`);
   - (5) 发送 `DeviceControlCommand::Exit` 并 `join()` `devices_thread` (`linux.rs:4598-4607`);
   - (6) **总线唯一所有权运行时断言**: 对 `linux.mmio_bus` 和 `linux.io_bus` 执行 `Arc::try_unwrap`, 若仍有未退出的线程持有 `Bus` 克隆则直接 `panic!("internal error: mmio_bus had more than one reference at shutdown")` (`linux.rs:4609-4626`);
   - (7) `mem::drop(linux)` 销毁所有设备 (触发 `WorkerThread::drop` 与 `ProxyDevice::drop`, `linux.rs:4630`);
   - (8) **在设备全部销毁后**, 才发送 `VmMemoryHandlerRequest::Exit` 与 `IrqHandlerRequest::Exit` 并 `join()` 这两个服务线程 (因为设备析构过程中可能继续发 `UnregisterMemory` / 注销 IRQ, `linux.rs:4632-4652`);
   - (9) `drop(hotplug_manager)` 关闭 `JailWarden`, 冲刷并 `join()` `metrics_thread`, 恢复 `stdin().set_canon_mode()` (`linux.rs:4657-4670`);
   - (10) 退回 `run_kvm` 执行 `drop(vm)`: 注释显式强调此时 vCPU 与设备 fd 已全部关闭, 且 `KvmVm` 结构体中 `vm: SafeDescriptor` 字段声明在 `guest_mem` 和 `mem_regions` 之前, 确保**先 `close(vm_fd)` 让内核一次性销毁 KVM 页表, 再 `munmap` 宿主内存**以规避逐槽失效性能悬崖 (`crosvm/src/crosvm/sys/linux.rs:1940-1943`, `crosvm/hypervisor/src/kvm/mod.rs:324-332`).
2. **块设备落盘语义与 `Drop` 反模式**:
   - `BlockAsync` 的落盘写在 `WorkerThread` 闭包退出路径上 (`run_worker` 因 `kill_evt` 退出后无条件执行 `disk_state.lock().await.disk_image.flush().await`, `crosvm/devices/device_virtio_block/src/asynchronous.rs:1100-1108`).
   - 注意 `AsyncDisk::flush()` 的具体语义: 对裸文件 `SingleFileDisk`, `flush()` 是**空操作 `Ok(())`** (不调 `fsync`/`fdatasync`, 仅依赖运行期 guest 发 `VIRTIO_BLK_T_FLUSH` 或写入后 60 秒 `flush_timer` 触发 `fdatasync`, `crosvm/disk/src/disk.rs:382-391`, `crosvm/disk/src/disk.rs:490-501`, `crosvm/devices/device_virtio_block/src/asynchronous.rs:923-931`); 对 `QcowFile`, `flush()` 会把内存中的 L1/L2/refcount 脏表刷盘并调 `self.fsync()` (`crosvm/disk/src/qcow/mod.rs:646-652`).
   - 对沙箱设备, `ProxyDevice::drop` 在主进程内调用 `self.sync_send(&Command::Shutdown)` 阻塞等待子进程先执行完 `drop(device)` (完成刷盘) 并回复 `CommandResult::Ok` 后才返回 (`crosvm/devices/src/proxy.rs:273-280`, `crosvm/devices/src/proxy.rs:655-659`).
   - **教训**: 把 `flush` 和跨进程同步 `Shutdown` 塞进 `Drop`, 导致 (a) 无法在热升级 `Handover` 时做 "静默放弃所有权而不刷盘" 的区分; (b) 任何线程或子进程卡死都会把 `Drop` 变成永久阻塞!
3. **悬挂线程与残留子进程的超时处理缺陷**:
   - **主进程内线程无超时**: `vcpu_handles` 的 `handle.join()`、`WorkerThread::drop` 的 `thread_handle.join()` 以及 `ProxyDevice::drop` 的 `sync_send(&Command::Shutdown)` **均无任何超时**! 一旦某个 vCPU 线程陷入内核 D 态、或某个设备子进程卡死 (未关闭 socket 但不回消息), 主进程就会永久卡死在 `run_control` 退出路径中, 根本走不到 `sys::cleanup()`, 更不会触发提前 `munmap` (但也永远退不出进程).
   - **子进程回收兜底自杀丢退出码 (`sys::cleanup`)**: 若 `run_control` 顺利返回, `crosvm_main` 调用 `sys::cleanup()` 轮询 `reap_child()` (`waitpid` `WNOHANG`) 最多 `100 * 10ms = 1000ms` (代码注释误写为 100ms); 若仍有子进程未退出, 调用 `kill_process_group()` 向整个进程组发送 **`SIGKILL`** (`crosvm/src/sys/linux/main.rs:38-78`, `crosvm/src/main.rs:901-905`), 连主进程自己也一并被 `SIGKILL` 杀死, 导致原本计算好的 `ExitState` 退出码 (如 `VmReset=32` / `GuestPanic=34`) 直接丢失变成信号死亡!
4. **退出事实汇聚缺失 (对比我们的 `ExitFacts` 并半格)**:
   - `run_control` 只用两个可变局部变量 `exit_state = ExitState::Stop` 和 `pvpanic_code = PvPanicCode::Unknown` (`crosvm/src/crosvm/sys/linux.rs:4269-4270`).
   - 当 guest 通过 `PvPanicPciDevice` 上报 panic 时, 主循环收到 `VmEventType::Panic(code)` 只改写 `pvpanic_code` 而不退出 (`break_to_wait = false`), 等后续另一条 `VmEvent` 触发退出时再用 `if pvpanic_code == PvPanicCode::Panicked { exit_state = ExitState::GuestPanic; }` 覆盖 (`crosvm/src/crosvm/sys/linux.rs:4341-4360`). 但如果紧随其后触发退出的是外部 `VmRequest::Exit` (`linux.rs:4517-4519`) 或子进程崩溃 `Token::ChildSignal` (`linux.rs:4455-4458`), **这两条分支完全忘记检查 `pvpanic_code`**, 导致 guest panic 事实被静默吞没!

---

## 5. Q7 & Q8: 控制 `Tube` 退出回复保证、信号处理与沙箱/Seccomp 安装时序

### 5.1 `VmRequest::Exit` 的响应投递保证与 Socket 清理

- **同步内核入队保证**:
  1. 客户端 (`crosvm stop`) 通过 `UnixSeqpacket::connect` 建立阻塞式 `AF_UNIX` `SOCK_SEQPACKET` 连接, `socket.send(&VmRequest::Exit)` 后立即阻塞于 `socket.recv()` (`crosvm/src/main.rs:180-182`, `crosvm/vm_control/src/sys/linux.rs:44-84`).
  2. 服务端 `process_vm_request` 对 `VmRequest::Exit` 返回 `VmRequestResult { response: Some(VmResponse::Ok), exit: true }` (`crosvm/src/crosvm/sys/linux.rs:3225-3227`).
  3. 在 `process_vm_control_event` (`crosvm/src/crosvm/sys/linux.rs:3618-3631`) 中, **服务端先同步调用 `tube.send(&response)`, 随后才返回 `exit_requested = true` 执行 `break 'wait`**.
  4. `Tube::send` 底层调用 `raw_sendmsg` (带 `MSG_NOSIGNAL`) 直接执行内核 `sendmsg(2)` 系统调用 (`crosvm/base/src/sys/unix/tube.rs:60-81`, `crosvm/base/src/sys/unix/sock_ctrl_msg.rs:260-305`). 对于 `AF_UNIX` `SOCK_SEQPACKET`, `sendmsg(2)` 返回成功意味着完整报文 (以及如 `GetVmDescriptor` 携带的 `SCM_RIGHTS` fd 副本) **已经原子写入客户端 socket 的内核接收队列**. 即便服务端紧接着退出循环、关闭服务端 fd 并退出进程, Linux 内核仍保证客户端 `recvmsg(2)` 先完整读出已入队的响应报文及 fd, 之后才会读到对端关闭 (`0` 字节).
  5. **对 Dragonball Evolved 的警示**: crosvm 能自然保证这一点, 是因为 `Tube::send` 在主循环线程直接同步完成了 `sendmsg(2)` 系统调用; 而我们的 `api-server` 使用异步 `hyper-uds` (`SOCK_STREAM` + 用户态 HTTP 写缓冲), handler 返回 `Response` 时字节仍在 Hyper 用户态缓冲中, 因此外壳层必须显式等待触发退出的那条 HTTP 连接完成 `flush` / `graceful_shutdown` 后才能销毁 Tokio runtime 退出进程 (验证 `H5`).
- **控制监听 Socket 路径清理**: `control_server_socket` 包装在 `UnlinkUnixSeqpacketListener` 中 (`crosvm/src/crosvm/sys/linux.rs:2136-2141`), 在 `run_control` 函数结束栈展开时由 `Drop` 调用 `remove_file(path)` 删除路径 (若通过 `/proc/self/fd/N` 继承则 `no_path == true`, 不执行 `remove_file`) (`crosvm/base/src/sys/unix/net.rs:584-621`, `crosvm/base/src/sys/unix/net.rs:770-778`).

### 5.2 信号处理机制与 `SIGTERM`/`SIGINT` 空白

- **全仓在 Linux 下仅注册了两类信号**:
  1. `SIGCHLD`: 在 `run_vm` 创建任何沙箱设备子进程**之前**通过 `SignalFd::new(libc::SIGCHLD)` 阻塞信号并创建 `signalfd` (`crosvm/src/crosvm/sys/linux.rs:2131-2134`), 注释特别警告信号掩码会跨 `clone`/`exec` 继承.
  2. `SIGRTMIN() + 0`: 在 `run_control` 启动 vCPU 线程前通过 `register_rt_signal_handler` 注册进程级处理器用于踢出 `KVM_RUN`, 在 vCPU 线程退出循环时 `block_signal`, 并在 join 完所有 vCPU 线程后 `clear_signal_handler` (`crosvm/src/crosvm/sys/linux.rs:3938`, `crosvm/src/crosvm/sys/linux.rs:4581`, `crosvm/src/crosvm/sys/linux/vcpu.rs:187-209`, `crosvm/src/crosvm/sys/linux/vcpu.rs:655-657`).
  3. `SIGPIPE`: 未设全局 `SIG_IGN`, 而是依赖 `ScmSocket` `sendmsg` 传 `MSG_NOSIGNAL` 局部规避 (`crosvm/base/src/sys/unix/sock_ctrl_msg.rs:263`).
- **Linux 下完全没有处理 `SIGTERM` 与 `SIGINT`**:
  - `run_control` 启动时调用 `stdin().set_raw_mode()` (`crosvm/src/crosvm/sys/linux.rs:3867-3869`), 终端按下 Ctrl-C 不会产生 `SIGINT`, 而是作为字节 `0x03` 发给 guest 串口.
  - 若外部向 crosvm 发送 `SIGTERM` 或 `SIGINT`, 进程直接按内核默认动作立即死亡: **不踢停 vCPU、不执行 `QcowFile::flush()` 刷盘、不执行 `UnlinkUnixSeqpacketListener::drop` 删除 socket 文件、也不执行 `stdin().set_canon_mode()` 恢复宿主机终端回显**! (只有 Windows 版在 `broker.rs:571` 挂了 Ctrl-C/SIGTERM 钩子).

### 5.3 沙箱 / Seccomp 安装与线程创建的严格偏序

1. **阶段一 (严格单线程期 -- 设备构建与 `Minijail::fork`)**:
   - `Minijail::fork` 在子进程内完成 PID/User/Mount/Net namespace 隔离、`pivot_root`、`RLIMIT_NOFILE`、关闭除 `keep_rds` 外全部 fd、`no_new_privs` 以及加载每设备专属 seccomp BPF 过滤器 (开启 `SECCOMP_RET_TRAP` / `TSYNC` 确保任一子线程违规即终止整个设备子进程) (`crosvm/jail/src/fork.rs:85-138`, `crosvm/jail/src/helpers.rs:187-354`).
   - **硬性铁律**: 所有 `Minijail::fork` **必须在主进程仍处于单线程时完成** (`crosvm/jail/src/fork.rs:98-99`, `crosvm/x86_64/src/lib.rs:1230-1232`).
   - 因此, 任何可能进沙箱的设备**严禁在 `new()` 构造函数中派生线程**, 必须推迟到 `fork_process` 子进程进入沙箱后调用的 `device.on_sandboxed()` (`VirtioDevice::on_device_sandboxed()`) 或运行期 `activate()` / `virtio_wake()` 中才派生 Worker 线程 (此时子进程已安装好 seccomp BPF, 新线程自动继承该过滤器) (`crosvm/devices/src/proxy.rs:375-388`, `crosvm/arch/src/lib.rs:939-955`, `crosvm/devices/src/virtio/pvclock.rs:1028-1030`, `crosvm/devices/src/virtio/pvclock.rs:1049-1053`).
   - 为了支持运行期 PCI 热插拔 (此时主进程早已多线程化, 无法再 `fork`), `run_vm` 在单线程启动最早期预先 fork 出一个始终保持单线程的 `JailWarden` 守护子进程, 运行期热插拔通过 `Tube` 请求 `JailWarden` 代为 fork 新的沙箱设备进程 (`crosvm/src/crosvm/sys/linux.rs:2112-2125`, `crosvm/src/crosvm/sys/linux/jail_warden.rs:81-120`).
2. **阶段二 (多线程启动期 -- 主进程降权但无 Seccomp)**:
   - 所有静态设备 `ProxyDevice::new` fork 完毕后, `x86_64::setup_acpi_devices` 与 `run_control` 才开始在主进程内创建多线程.
   - 在启动 `device_control` 和 `crosvm_vcpu*` 线程前, 主进程仅调用 `drop_capabilities()` 清空 Linux capabilities (`crosvm/src/crosvm/sys/linux.rs:3907-3910`), **主进程控制线程与所有 vCPU 线程均未安装 seccomp BPF 过滤器**! (这一点不如 Firecracker / Cloud Hypervisor 按线程角色对 vCPU 和 VMM 线程安装严格 seccomp 紧凑).

---

## 6. 对 Dragonball Evolved 的直接启示

1. **Q1 状态压缩 (`H1` 成立, 但必须区分 `Pausing` 与 `Paused`)**:
   - crosvm 用同一套暂停态统一承载 `--suspended` 冷启动待唤醒与 `--restore --suspended` 冷恢复待唤醒, 验证了 `H1` (`Owned { guest: Guest::Paused }`) 完全可行.
   - 但 crosvm 用单一 `VmRunMode::Suspending` 混用 "正在停" 与 "已停妥" 导致必须到处发阻塞式 `GetStates` RPC 且易发生并发撕裂; 我们在类型与决策层必须严格区分 `Guest::Busy(Pausing)` 与携带 `AllParked` 证明的 `Guest::Paused`.
2. **Q2 慢路径收敛与无死锁单线程事件循环 (`H2` & `H4`)**:
   - crosvm `vcpu_loop` 的 "`kvm_run.immediate_exit = 1` 在在途 PIO/MMIO 处理期间保持不清除, 驱动一次额外 `KVM_RUN` 完成内核 `complete_userspace_io` 并收到 `-EINTR` 后才清零停靠" 是经过大规模生产验证的精巧机制, 应在 `lifelab` L1 探针中逐一实测单次/多段 PIO 与跨页 MMIO!
   - 同时, crosvm 因在主控制循环内同步阻塞 `recv()` 而被迫拆出 4 个辅助线程来解锁反转死锁, 反面证明了 `vmm-main` **绝不能在请求处理函数中同步阻塞等待 vCPU 停靠**, 必须在顶层单线程循环中以 `Guest::Busy(Pausing)` 继续异步消费并应答在途 `VcpuSlowExit`, 收齐全部 vCPU `-EINTR` 停靠确认后再停靠设备 Worker (严格遵循 `停 vCPU -> 停设备` 与 `醒设备 -> 跑 vCPU` 的对称偏序).
   - Worker 停靠模式选择: 若采用单进程多线程 + 按线程级安装 seccomp, `BlockAsync` 的 **"线程与 `io_uring` 常驻 + 任务级排空并按值归还 `Queue`/`Core`"** 比频繁销毁重建线程更契合线程级 seccomp (避免 `Paused -> Running` 时拥有 `clone` 权限) 且唤醒延迟极低; 在 `Handover` 或 `Stopping` 时再令 Worker 线程彻底退出.
3. **Q3 时钟与中断芯片提取时机**:
   - 规避 crosvm `do_snapshot` 漏调 `KVM_GET_CLOCK` 的 Bug 与按需 `KVM_GET_*` 非幂等问题: 每次进入 `Guest::Paused` 的 Stage 2 立即执行: (a) 每核 `KVM_KVMCLOCK_CTRL`, (b) `KVM_GET_CLOCK` (恢复时 `flags = 0` 调 `KVM_SET_CLOCK`), (c) 提取全量 `FrozenKvmState`, 使 `PausedGuest` 成为零 ioctl、字节级幂等的纯数据快照源; 并在恢复 LAPIC 时纳入 Intel APICv `KVM_SET_LAPIC` PIR 清零的 MSI 重注验证 (`lifelab` L2).
   - 冷恢复激活 Virtio 队列后, 借鉴 `VirtioPciDevice::restore` **主动 `signal()` 所有已激活队列的 `queue_evt`**, 消除未排空环的丢通知饥饿隐患.
4. **Q5 / Q7 / Q8 `Drop` 铁律、退出事实半格与外壳收尾握手 (`H3` & `H5`)**:
   - 严禁像 crosvm `BlockAsync` / `ProxyDevice` / `UnlinkUnixSeqpacketListener` 那样把刷盘、跨端同步停机等待或 `unlink` 写进 `Drop`; 必须拆成按值消费 `Owned` 的本机 `Stopping` (显式刷盘 + 有界超时 join + 凭 `AllExited` 证明先关 `VmFd` 后 `munmap`, 超时未获 `AllExited` 则故意跳过 `munmap` 直接退出进程交由内核回收, 绝不用 `killpg(SIGKILL)` 自杀丢退出码!) 与静默 `Handover` 两条互斥路径.
   - 用 `ExitFacts` 并半格取代 crosvm 易丢失 `pvpanic_code` 的单标量覆盖逻辑, 并在进程外壳显式接入幂等/升级式 `SIGTERM`/`SIGINT` 处理与 UDS HTTP 响应刷空握手.

# VMM 生命周期对照调研 (M0)

> 状态: M0 调研综合 (2026-12-09). 分对象原始报告见 `docs/drafts/lifecycle-survey/{qemu,cloud-hypervisor,firecracker,crosvm,linux-kvm}.md`. 研究计划见 `docs/drafts/lifecycle-research.md`.

## 1. 总览

| 问题 | QEMU (`e138ee8ccd`) | Cloud Hypervisor (`4ba01039f`) | Firecracker (`965ce68f7`) | crosvm (`9596d8cb7`) | Linux KVM 约束 (`d06ce6f1eb5e`) | 本仓现状 |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| Q1 状态空间与请求准入 | 扁平 16 态 `RunState` + 正交 `MachineInitPhase`; 非法转移 `abort()`; `-S` 落 `PRELAUNCH` 而 `-incoming -S` 落 `PAUSED`; 准入散落各 handler | 外层 `VmOwnership` (`None` / `Owned` / `Migration`) + 内层 5 态 `VmState`; `vm.create` 仅存配置凭空合成 `Created`, `vm.shutdown` 删 `Vm` 退回 `Created`; 准入分散三处 | `Preboot` 与 `Runtime` 双控制器双循环隔离; `VmState` 仅 3 态 (`NotStarted` / `Paused` / `Running`); 构建与恢复底层统一落地 `Paused` | 无顶层状态机, 分散于每核 `VmRunMode` (4 态, `Suspending` 混用停靠中与已停妥) 与 `DevicesState`; 构建 `--suspended` 与恢复 `--suspended` 共享同一暂停态 | `VmFd` 与 `VcpuFd` 创建后仅区分内核 `mp_state` (`RUNNABLE` / `HALTED` / `UNINITIALIZED` 等), 无 `Built` 与 `Paused` 区分 | `docs/lifecycle.md` 双层 `Vmm` + `Guest` (无 `Built` 与常驻 `Stopped`); `crates/api` 尚留有 `Build` + `Start` 与 `Built` / `Stopped` |
| Q2 慢路径收敛与两阶段静止 | BQL 串行控制面与非无锁 MMIO; `pause_all_vcpus` 放 BQL 等条件变量致状态可被篡改; `exit_request` + `SIG_IPI` + `immediate_exit` 重入 `KVM_RUN` 收敛 I/O, 再 `bdrv_drain_all` | vCPU 同步跑 `BusDevice`; `SIGRTMIN` 后仅单次 `immediate_exit` `KVM_RUN` (多段 MMIO 有半指令隐患); Virtio 激活 `Barrier` 与 ACPI 自旋锁可死锁并撕裂状态; Worker 停靠保留线程 | vCPU 同步跑 `BusDevice`, 紧循环内保持 `immediate_exit=1` 直至 `KVM_RUN` 返回 `EINTR` (含单测); 但 `pause_vm` 不停多队列 `blk_worker` 也不排空在途 `io_uring` | `SIGRTMIN` 直写 `immediate_exit=1`, 慢路径返回不清除, 自动重入 `KVM_RUN` 直至 `-EINTR`; 先停 vCPU 后 `SleepDevices`, Worker 退出或常驻任务排空并按值归还 `Queue` | `x86.c:9052-9066` 先执行 `complete_userspace_io` 后查 `wants_to_run` (`-EINTR`); 多段 MMIO `cui` 返回 `0` 直接退回用户态, 须循环至 `-EINTR`; 跳过重入会丢第 2 段 MMIO 写 | `KvmVcpu::run` 仅在 `EINTR` 时清零 `immediate_exit` (`kvm/vcpu.rs:78-87`); `snapshot.md` 已草拟两阶段静止, 需改为 `while` 循环收敛多段 I/O |
| Q3 时钟、定时器与状态提取时机 | `vm_stop` 冻结 `QEMU_CLOCK_VIRTUAL`、读 `KVM_GET_CLOCK` 与 `PIT2`, 但惰性同步寄存器 (`vcpu_dirty`), 引发 `-incoming -S` 覆写迁入 PIT/clock Bug; `vm_start` 调 `SET_CLOCK` + `KVMCLOCK_CTRL` | `pause` 仅抓 `saved_clock` (恢复保留 `REALTIME` 前推挂钟), `snapshot` 才按需并行提取全量寄存器; 强制 `SPLIT_IRQCHIP` 无 `PIT2`, 彻底规避内核 PIT 竞态 | `pause_vm` 仅调 `KVMCLOCK_CTRL`, 不冻 `kvmclock`/TSC (原地恢复时间前跳), `create_snapshot` 才提取状态; `TSC_DEADLINE` 零值修补并拆至末尾 chunk | `SuspendVm` 调 `KVMCLOCK_CTRL` + `GET_CLOCK` (恢复 `flags=0` 抹除暂停时长); `do_snapshot` 直接拍运行态漏调 `GET_CLOCK` 致冷恢复丢时钟, 且按需 `GET` 破坏幂等; 含 APICv PIR 重注补丁 | `SET_CLOCK` 仅消费 `REALTIME` 位 (清零即冻结暂停时长); `KVMCLOCK_CTRL` 未激活返 `-EINVAL`; `GET_MP_STATE` 消化 INIT/SIPI 改 `CS:RIP`; `PIT2` 后台不停表且 `mode=0` 恢复伪造中断; `WALL_CLOCK` MSR 须晚于 `SET_CLOCK` | `kvm-boot-ordering.md` 与 `snapshot.md` 已定 `MP_STATE` 首提与 `NoIrqchip` 序, 但 `KVM_SET_MSRS` 早于 `TSC` 对齐及 `KVM_SET_CLOCK` 存在 `WALL_CLOCK` / `TSC_DEADLINE` 顺序缺陷; 当前启用内核 `PIT2` |
| Q4 四类操作并发、抢占与超时 | BQL 串行命令; 全局单槽 `shutdown_requested` / `vmstop_requested` 后写覆盖先写; `blk_error_action` 与 `cont` 竞态被迫伪造 `STOP`+`RESUME` 事件 | `VmOwnership::Migration` 按值搬走 `Vm` 冻结冲突 API (`409`); 但迁移期 `SIGTERM` / `GuestExit` / `Reset` 抢占缺失 (`TODO` 报错阻塞); `power-button` 无超时升级 | `Preboot` / `Runtime` 串行阻塞处理单请求; `Running` 与 `Paused` 除 `CreateSnapshot` 外全放行; `SendCtrlAltDel` 无超时升级 | 主循环同步阻塞执行 RPC, 历史上多次锁反转被迫拆出 4 个辅助线程; `--force-s2idle` 15s 异步等待无准入保护; `Sleep` 态发 `SuspendVcpus` 可死锁 `PvClock` | 内核 ioctl 无事务回滚, `vcpu` 阻塞于 `TASK_INTERRUPTIBLE` (`vcpu_block`) 可由信号任意时刻打断返回 `-EINTR` | `docs/lifecycle.md` 已确立四类操作与 `Busy -> Stopping` 单调抢占及 `ShutdownWithStrategy` 升级框架, 代码待实现 (`vmm_main` 为 `todo!()`) |
| Q5 `Owner` 析构、`Stopping`、`ExitFacts` 与移交 | 正常退出不 join vCPU、不析构 QOM、不 `munmap` RAM (避开 UAF 但无卡死超时); 提交前 `bdrv_inactivate_all` 置 `BDRV_O_INACTIVE` 并放文件锁防源端误刷, 回滚抢锁失败识别脑裂; 故障驻留分 4 个 `RunState` | `Drop` 含重副作用: 迁移提交后源端 `QcowMetadata::drop` 无锁覆写共享盘清零 `DIRTY` 位 (严重 Bug!), 回滚漏重加盘锁; `UringDataIo::drop` 排空失败 `mem::forget` 保 DMA 安全; 共用无载荷 `exit_evt` 致 panic 退出码变 `0` | 拆解全藏 `Drop`: `VcpuHandle::drop` 1s 超时直接 `panic!` (`abort`) 跳过 `VirtioBlock::drop` 丢 `Writeback` 刷盘; `WorkerHandle` 无界 `join` 卡死; 并发退出吞错误码; UFFD UDS 靠 `forget(socket)` 保连接 | 刷盘与子进程同步 `Shutdown` 塞入 `Drop`, 无超时 `join` 可永久挂死; 子进程回收超时调 `kill_process_group(SIGKILL)` 自杀丢退出码; `Exit` / `ChildSignal` 分支漏查 `pvpanic_code` | `close(vm_fd)` 先于 `munmap` 可由内核批量回收 EPT 避开逐槽失效开销; 进程 `_exit` / `exit` 由内核原子回收线程与 `mm_struct` | `crates/memory` `HostMemory::drop` 要求所有 HVA 持有者已退出; `docs/lifecycle.md` 已提 `ExitFacts` 并半格、`ErrorHeld` 与 `StoppingTimeout`, 需落实 `AllExited` 门控 `HostMemory` 释放与无副作用 `Drop` |
| Q6 硬复位 (`ResetVm`) 与重启策略 | `-action reboot=reset/shutdown` (连 QMP `system_reset` 一并拦截); 原地复用 `vmfd` / `vcpu_fd` / RAM / 后端 fd, 三阶段 `Resettable` 重装 ROM; `VirtioMemSystemReset` 独立于设备级 reset | `--guest-reset-action` (`ResetVm` / `ExitVmm` / `ShutdownVm`); `vm_reboot` **非原地复位**, 而是彻底销毁重建 `Vm` (仅复用宿主 console listener); `Mem::reset` 设备级保留已插块 | 单进程单生命周期 (`RebootPolicy::Exit`): 无 `Reset` API, `i8042` `0xfe` 与 `SYSTEM_EVENT_RESET` 正常退出 (`0`), x86 triple fault (`KVM_EXIT_SHUTDOWN`) 报错退出 (`1`) | 无原地复位与 `Reset` API: `0xcf9` / `i8042` / `SYSTEM_EVENT_RESET` 返回 `ExitState::Reset` (退出码 `32`) 交外部守护进程重建; x86 triple fault 返 `Stop (0)` | **无 VM / vCPU reset ioctl**, `IRQCHIP`/`PIT2` 不可重建; 原地复用须手工排空 `cui`、拉低 `KVM_IRQ_LINE`、置 `PIT2 mode=0xff` 停表、清零全部 KVM PV 写内存 MSR, 且 `CPUID2` 运行后不可改 | `docs/lifecycle.md` 已列 `Guest::Busy(Resetting)`, 默认策略 (`Exit` vs `Reset`) 及原地复用 vs 进程退出边界待拍板 |
| Q7 构建与冷恢复流水线及失败隔离 | 单向 `MachineInitPhase` CLI 构建, 失败直接 `exit`; `cpr-transfer` 在建设备前先收齐 `SCM_RIGHTS` fd 表 | `Vm::new` 先 `SPLIT_IRQCHIP` 后 memslot/vCPU; `vm_create` 与 `vm_boot` 半途失败**不回滚** `vm_config` / 半成品 `Owned(vm)`, 污染控制面状态 | 先集中设 memslot 后 `IRQCHIP` / `vCPU` (避 6.18+ SRCU 延迟); `build` 半途失败退回 `Preboot` 但残留 `EventManager` 订阅者与 `blk_worker` 线程; `LoadSnapshot` 失败直接杀进程 | CLI 线性构建, 沙箱设备须在单线程期 `Minijail::fork`, 运行期热插靠早期预 fork 的单线程 `JailWarden` 代劳 | 6.18+ `kvm_io_bus_register_dev` 触发 `1-3 jiffies` SRCU GP (`NoIrqchip` 集中设 slot 可避开); `created_vcpus == 0` 前须完成 `IRQCHIP` 与 VM 级 `TSC_KHZ` | `KvmVm<NoIrqchip -> IrqchipReady>` 与 `crates/memory::validate_restore` 已用 typestate 固化部分偏序; 需按值局部构造实现失败零污染退回 `Configuring` |
| Q8 进程外壳、信号、UDS 收尾与 Seccomp | `SIGPIPE` 忽略, 其余部分走 `signalfd`, `SIGINT`/`SIGTERM` 异步 handler 幂等无升级 (卡死无法逃生); `monitor_cleanup` 排空协程 + `monitor_flush` 保 `quit` 应答; `-async-teardown` `CLONE_VM` 异步拆页表; 全局黑名单 seccomp | 专属信号线程消费 `SIGTERM`/`SIGINT` (漏 `SIGHUP`); `http_api_graceful_shutdown` 调 `flush_outgoing_writes` + 伴生 `.lock` 文件锁安全 unlink; `Thread::Vmm` 过早装 seccomp 致父子 BPF 继承膨胀, vCPU 跑设备致白名单失守 | **未捕获 `SIGTERM`/`SIGINT` (`SIG_DFL` 裸死丢刷盘)**; 致命信号 handler 非信号安全打日志后 `_exit`; `api_kill_switch` + `flush_outgoing_writes` 保应答, 不 unlink socket; 4 角色 seccomp 严密但 `Preboot` 期主线程无保护 | **Linux 未捕获 `SIGTERM`/`SIGINT` (裸死丢刷盘与终端恢复)**; 同步 `SOCK_SEQPACKET` `sendmsg` 天然保 `Exit` 应答与 `SCM_RIGHTS` 入队; 设备子进程 `minijail` seccomp, 但主进程与 vCPU 无 seccomp | `AF_UNIX` 已入内核接收队列的数据与 `SCM_RIGHTS` fd 在服务端 `close`/`exit` 后仍可被客户端完整 `recvmsg`; `seccomp` BPF 父子线程强制叠加求交集 | `hyper-uds` `graceful_shutdown` 已等待在途连接发完响应 (`server.rs:35-59,95-120`), 但缺线性 `ReplyToken`、`RemoveApiSockGuard` 无锁无条件 unlink、`init.rs` 仅收一次信号且未忽略 `SIGPIPE`、`VmmServer` 用了无界通道 |
| Q9 形式化与可验证切分 | 全局可变状态 + BQL 放锁重入 + QOM 回调耦合, 极难形式化建模 | `VmOwnership` 体现按值隔离雏形, 但网状 `Arc<Mutex<...>>` 与 `Drop` I/O 破坏纯度 | 状态极简, Kani 已用于局部内存/队列原语, 但生命周期与 `EventManager`/隐式 `Drop` 耦合 | `VirtioDevice::virtio_sleep` 队列按值归还清晰, 但状态分散于多线程局部变量与阻塞 Tube RPC | UAPI 偏序、幂等性与不可导出内部态 (`cui`/`emulate_ctxt`) 边界明确, 易于编码为 typestate 与协议前置条件 | `AGENTS.md` 与 `crates/memory` 已跑通 "纯决策层 (`proptest`) + TLA+ 协议规约 + 薄外壳 typestate" 范式, 可直接复用于生命周期 |

---

## 2. 逐问题对照

### Q1 状态空间、构建阶段与外部 API 契约对齐

- **各实现做法**:
  - **QEMU**: 将构建、运行、暂停、迁移与故障塞进单一 16 态全局枚举 `RunState` (`qemu/qapi/run-state.json:57-61`), 非法转移直接 `abort()` (`qemu/system/runstate.c:234-253`). 冷启动 `-S` 停在 `RUN_STATE_PRELAUNCH` (`qemu/system/vl.c:2850-2866`), 而热迁入 `-incoming -S` 却停在 `RUN_STATE_PAUSED` (`qemu/migration/migration.c:711-730`), 且迁入期收到 `stop`/`cont` 靠旁路全局变量 `autostart` 偷记意图 (`qemu/monitor/qmp-cmds.c:60-64,104-106`); 命令准入散落在各 handler 的手工 `runstate_check` 中 (`qemu/monitor/qmp-cmds.c:67-118`).
  - **Cloud Hypervisor**: 外层 `VmOwnership` (`None` / `Owned(Box<Vm>)` / `Migration`, `cloud-hypervisor/vmm/src/lib.rs:681-695`) 套内层 5 态 `VmState` (`Created` / `Running` / `Shutdown` / `Paused` / `BreakPoint`, `cloud-hypervisor/vmm/src/vm.rs:336-380`). `vm.create` 完全不建 `Vm` 仅存 `Option<VmConfig>`, `vm.info` 据此凭空合成 `VmState::Created` (`lib.rs:2478-2503,2797-2804`); `vm.shutdown` 销毁 `Vm` 保留 `vm_config`, 使 `vm.info` 诡异地退回 `Created` (`lib.rs:2709-2719`); `vm.restore` 则直接构造处于 `VmState::Paused` 的 `Vm` (`vm.rs:659-663`). 准入检查分散在 `Vmm`、`Vm::valid_transition` 与裸 `if` 中, 非法转移在 HTTP 层落入 `500 InternalServerError` (`api/http/mod.rs:112-144`).
  - **Firecracker**: 用 `PrebootApiController` (同步阻塞配置循环) 与 `RuntimeApiController` (`epoll` 运行循环) 在结构上切分构建期与运行期 (`firecracker/src/vmm/src/rpc_interface.rs:392-457,783-976`), 对外 `VmState` 仅 `NotStarted`、`Paused`、`Running` 三态 (`vmm_config/instance_info.rs:9-17`). **关键事实**: 冷启动 `build_microvm_for_boot` 与快照恢复 `build_microvm_from_snapshot` 在底层**统一产出 `VmState::Paused` 的 `Vmm`** (`builder.rs:402-412,662-672`); `StartMicroVm` 只是构建后立即调 `resume_vm()`, `LoadSnapshot` 则按 `resume_vm: bool` 决定留在 `Paused` 还是进 `Running`. 但 Firecracker 在 `Runtime` 内几乎未做 `Running` vs `Paused` 准入隔离 (仅 `CreateSnapshot` 检查 `Paused`), 且 `LoadSnapshot(resume_vm: false)` 存在误入外层 `event_manager.run()` 轮询宿主 epoll 的不对称 Bug (`api_server_adapter.rs:69-72,107-128`).
  - **crosvm**: 无交互配置态与常驻 `Stopped` 态, 也无顶层状态机; 冷启动 `--suspended` 与冷恢复 `--restore --suspended` 共享完全相同的暂停表示 (`DevicesState::Sleep` + `VmRunMode::Suspending`, `crosvm/src/crosvm/sys/linux.rs:4010-4038,4210-4245`). 但因 `VmRunMode` 没有区分 `Suspending` 与 `Suspended` (`crosvm/vm_control/src/lib.rs:177-187,1992-2004`), 主线程必须额外发阻塞 `GetStates` RPC 充当屏障, 且在 `Sleep` 态误发 `SuspendVcpus` 会死锁 `PvClock` (`linux.rs:3450-3464`).
  - **本仓现状**: `docs/lifecycle.md` 定义 `Vmm = Configuring | Importing | Owned { guest } | Stopping | ErrorHeld` 与 `Guest = Running | Paused | Busy`, 不设 `Built` 与常驻 `Stopped`; 而 `crates/api/src/lifecycle.rs:1-13` 同时暴露 `Build` 与 `Start`, `crates/api/src/instance_info.rs:16-38` 包含 `Built` 与 `Stopped`.
- **Linux KVM 约束**:
  - KVM 内核没有 "VM 已构建未启动 (`Built`)" 与 "VM 已暂停 (`Paused`)" 的状态区分; 一旦 `VmFd`、`VcpuFd` 及初始寄存器/MP_STATE 就位, 首次 `KVM_RUN` 与暂停后再次 `KVM_RUN` 在内核入口路径上完全同构 (`linux/arch/x86/kvm/x86.c:8967-9073`).
- **对我们的含义**:
  - **证实 H1**: Firecracker 与 crosvm 的正例及 QEMU (`PRELAUNCH` vs `PAUSED` 分裂致 `-incoming -S` Bug)、Cloud Hypervisor (合成 `Created` 假态) 的反例共同证明, **"已构建待首次运行" 与 "快照/迁入恢复完成待唤醒" 在内部领域模型中应统一表示为 `Vmm::Owned { guest: Guest::Paused }`** (辅以纯数据字段 `has_ever_run: bool` 记录是否已执行过首条指令).
  - **严格区分过渡态与稳定态**: 内部 `Guest::Busy(Pausing | Resuming | Resetting)` 与 `Guest::Paused` (持 `AllParked` 证明) 必须在类型上分离, 避免 crosvm `Suspending` 二义性; 对外 `VmState` 应删除 `Built` 与常驻 `Stopped` (退出信息由终结报告承载), 并补齐 `Importing`、`Resetting`、`ErrorHeld` 投影.
  - **准入纯函数化**: 所有 `(StateSummary, OperationKind) -> Result<Admit, RejectReason>` 收拢为决策层单一穷尽纯函数表, 映射为确定性客户端错误码 (如 HTTP `409 Conflict`), 永不 `abort()` 或落入 `500`.
- **待决项**:
  - 外部 `crates/api` 是否同时保留 `Build` (`Configuring -> Owned::Paused`) 与一步式 `Start` (在 `Configuring` 下等价于 `Build + Resume`, 在 `Owned::Paused` 下等价于 `Resume`), 见 §3.3 **D1**.

---

### Q2 慢路径退出、`immediate_exit` 与两阶段静止 (`Quiesce`) 协议

- **各实现做法**:
  - **QEMU**: 控制面与非 `lockless_io` MMIO 共用全局 BQL (`qemu/system/physmem.c:3242-3255`). `pause_all_vcpus` 先冻结虚拟时钟 timer, 再 `store_release(&cpu->exit_request, true)` + `pthread_kill(SIG_IPI)` (信号处理器置 `immediate_exit = 1`), 随后**释放 BQL 等待 `qemu_pause_cond`** (`qemu/system/cpus.c:586-611`), 放锁期间 `current_run_state` 可能被其他线程篡改 (`qemu/system/runstate.c:1050-1053`). vCPU 侧在慢路径 PIO/MMIO 处理后回到内层循环顶部见 `exit_request` 置 `immediate_exit = 1` 并重入一次 `KVM_RUN` 完成 `complete_userspace_io` 拿 `-EINTR` (`qemu/accel/kvm/kvm-all.c:3480-3517`). vCPU 停妥后 `do_vm_stop` 调 `bdrv_drain_all()` + `bdrv_flush_all()` 排空 AIO (`runstate.c:446-452`).
  - **Cloud Hypervisor**: 无慢路径转发通道, vCPU 线程直接持锁调用 `BusDeviceSync` (`cloud-hypervisor/vmm/src/cpu.rs:1438`). `Vm::pause` 遵循 **先停 vCPU -> 抓时钟 -> 停设备 (`DeviceTree` 无序遍历) -> `Resume` 严格逆序** (`cloud-hypervisor/vmm/src/vm.rs:2888-2945`). Virtio Worker 线程跨 `pause/resume` 保持存活睡在 `Condvar` 上 (`virtio-devices/src/thread_helper.rs:20-121`; `virtio-block` 先置 `draining_active_requests` 排空在途请求并 `sync_metadata()` 后才停 Worker, `block.rs:1343-1365`). **三大实锤缺陷**: (A) guest 写 `DRIVER_OK` 阻塞于 `Barrier::new(2)` 与 `CpuManager::pause()` 1s 超时死锁, 失败返回未回滚 `vcpus_pause_signalled = true` 导致状态永久撕裂 (`pci_device.rs:1333-1344`, `cpu.rs:2784-2788`); (B) ACPI / i8042 / CMOS 复位写端口在设备锁内死循环 `while !vcpus_kill_signalled` 与 `pause`/迁移死锁 (`devices/src/acpi.rs:89-110`); (C) `immediate_exit` 收敛仅调**单次** `lock.run()`, 多段拆分 I/O 或非 `Ignore` 返回会遗留半条指令或永久卡死 (`cpu.rs:1399-1405`).
  - **Firecracker**: 主线程写通道 -> `set_kvm_immediate_exit(1)` -> `Release` fence -> `SIGRTMIN` (`firecracker/src/vmm/src/vstate/vcpu.rs:618-632`). vCPU 在 `running()` 紧循环内处理完 PIO/MMIO (`Handled`) 后不查通道直接重入 `KVM_RUN`, 仅在收到 `EINTR` 时清零 `immediate_exit` 并跳出循环响应 `VcpuEvent::Pause` (`vstate/vcpu.rs:245-284,411-415`, 含单测 `test_immediate_exit_completes_pending_mmio_load`, `1030-1067`). **严重静止漏洞**: `Vmm::pause_vm` (`src/vmm/src/lib.rs:535-548`) 完全不通知 `DeviceManager`, 导致多队列 `ThreadedWorker` (`blk_worker`) 线程在 `Paused` 期间仍处于 `Running` 继续消费队列并改写 guest RAM, 单队列 `io_uring` 在途 SQE 也未排空, 直至 `create_snapshot -> prepare_save` 才真正排空 (`devices/virtio/block/virtio/worker.rs:298-320,591-608`).
  - **crosvm**: `SIGRTMIN+0` handler 直写 `(*run).immediate_exit = 1`; 用户态慢路径返回时 `interrupted_by_signal` 为 `false`, 故不清除 `immediate_exit` 自动重入 `KVM_RUN` 直至收到 `-EINTR` 才进 `'state_loop` 停靠并按 FIFO 回复 `GetStates` (`crosvm/src/crosvm/sys/linux/vcpu.rs:232-279,373-403,523-536`). 遵循 **先停 vCPU -> `SleepDevices` -> `WakeDevices` -> 启 vCPU** 对称偏序 (`vm_control/src/lib.rs:2298-2384`). `VirtioPciDevice::sleep` 调用 `virtio_sleep() -> Option<BTreeMap<usize, Queue>>` 将队列**按值归还**传输层统一快照 (`virtio_pci_device.rs:1249-1345`); 设备侧并存两种模式: 简单设备 (`Rng`/`PvClock`) 退出线程返回 `Queue`, 重状态设备 (`BlockAsync`) **保留常驻 Worker 线程与异步 `Executor`**, 用 `select_biased!` 停队列任务、排空在途块 I/O、刷盘并经 `oneshot` 按值归还 `Queue` (`asynchronous.rs:332-348,585-613,1135-1157`), 冷恢复唤醒时主动 `signal()` 所有激活 `queue_evt` 防丢通知饥饿 (`virtio_pci_device.rs:1468-1479`).
  - **本仓现状**: `KvmVcpu::run()` 已实现 "仅在 `EINTR` 时清零 `immediate_exit`" (`crates/vmm/src/kvm/vcpu.rs:78-87`); `docs/drafts/snapshot.md:20-34` 已提出 `vmm-main` 单线程在 `Pausing` 期继续服务慢路径的两阶段静止协议.
- **Linux KVM 约束**:
  - **顺序铁证 (`linux/virt/kvm/kvm_main.c:4578-4580`, `linux/arch/x86/kvm/x86.c:8984-9066`)**: `KVM_RUN` 入口采样 `wants_to_run = !immediate_exit`. 除 `UNINITIALIZED` AP 核直接返回 `-EINTR` (`8984-8988`) 外, `kvm_arch_vcpu_ioctl_run` **严格先执行 `vcpu->arch.complete_userspace_io(vcpu)` (`9052-9058`), 后检查 `if (!vcpu->wants_to_run) return -EINTR;` (`9063-9066`)**, 绝不进入 `vcpu_run` 执行下一条 guest 指令.
  - **多段拆分 I/O 必走循环 (`linux/arch/x86/kvm/x86.c:6557-6563,8886-8928`)**: 遍历 x86 全部 21 个 `complete_userspace_io` 回调, 跨页非对齐 MMIO (`KVM_MAX_MMIO_FRAGMENTS == 2`)、`> 8B` SSE/AVX MMIO (按 8B 切片)、对 MMIO 的 RMW 指令读后转写阶段、以及目标为 MMIO 的 `INS`, 其 `complete_emulated_mmio` 会重挂自身并**返回 `r = 0`**, 在 `9056` 行 `if (r <= 0) goto out;` 直接退回用户态报下一段 `KVM_EXIT_MMIO`, **跳过 `-EINTR` 检查**! (注: 普通针对 RAM 的 `REP OUTS` 无 `cui` 回调、`REP INS` 单次重入写完最多 1024B 缓冲后即返回 `r = 1` 停在合法的 `RCX` 迭代边界, `emulate.c:1359-1392,5547-5566`.)
  - **不收敛直接快照的数据损坏后果 (`x86.c:5260-5267,6590`)**: 内核无任何 UAPI 导出 `complete_userspace_io`、`mmio_fragments` 或 `emulate_ctxt` (`api.rst:6965-6977`). 最致命的是多段 `MMIO Write`: KVM 在报出第 1 段 `KVM_EXIT_MMIO` **之前**已将 `RIP` 推进到下一条指令! 若不循环重入 `KVM_RUN` 走完第 2 段就直接 `KVM_GET_REGS`, 快照恢复后第 2 段写入将永久静默丢失.
  - **内核态 `HLT` 踢醒安全性 (`x86.c:8675-8682,8794-8802`)**: `HLT` 进入 `vcpu_block` 前已推进 `RIP` 并置 `KVM_MP_STATE_HALTED`; 信号打断睡眠时若无并发 guest 唤醒中断, `vcpu_block` 提前返回保持 `KVM_MP_STATE_HALTED` 不变并向用户态返回 `-EINTR`.
- **对我们的含义**:
  - **修正并证实 H4**: vCPU 侧 Stage 1 收敛必须写成 **`while` 循环** (置 `immediate_exit = 1`, 若上一轮或本轮 `KVM_RUN` 产出慢路径退出则继续向 `vmm-main` 请求完成并重入 `KVM_RUN`, 直至收到 `VcpuExit::Interrupted` 即 `-EINTR`, 单条 x86 指令上界 <= 10 步), 修正 `docs/drafts/snapshot.md:24` 的 "单次 `KVM_RUN`" 措辞并规避 Cloud Hypervisor 缺陷 C.
  - **从拓扑构造上根除死锁 (证实 H2 + L2 + L3)**: (1) vCPU 线程绝不持设备锁、绝不阻塞在跨线程 `Barrier` 或设备内部自旋等待上; guest 写 `0xcf9` / `i8042` / ACPI S5 / `DRIVER_OK` 一律作为普通慢路径消息交 `vmm-main` 同步更新状态并立即应答 vCPU; (2) `vmm-main` 在 `Guest::Busy(Pausing)` 期间不阻塞在函数栈内 `recv()`, 而是在顶层事件循环中继续消费 `VcpuSlowExit` 直至收齐全部 vCPU 停靠回执, **随后再**按序停靠设备 Worker (排空 `io_uring`/AIO 并按值归还 `Core`) 与等待内存 `pending_retires == 0`, 唤醒时严格逆序 (`先醒设备 + 重敲激活 queue_evt -> 后跑 vCPU`).
  - **Worker 停靠模式**: 推荐采用 crosvm `BlockAsync` 式的 **"Worker 线程与 `io_uring` 常驻 + 队列/任务级排空并按值向 `vmm-main` 归还 `Core`"**, 兼顾编译期唯一所有权 (`Paused` 期 Worker 零 `Core` 零客体内存租约)、亚毫秒级 `Resume` 延迟以及严格线程级 seccomp (`vmm-main` / `worker` 在运行期无需保留线程 `clone` 权限).
- **待决项 / M1 探针验证点**:
  - 在 `lifelab` **L1** 中用真实 `/dev/kvm` 实测单次 PIO、`REP INS/OUTS`、跨页 MMIO、16B XMM MMIO Write 与内核态 `HLT` 在并发 kick 下的收敛步数与寄存器状态;
  - 评审拍板 Worker 常驻停靠归还 `Core` 方案, 见 §3.3 **D2**.

---

### Q3 时间、时钟与内核态中断/定时器在暂停、恢复与快照间的连续性

- **各实现做法**:
  - **QEMU**: `vm_stop` 调 `cpu_disable_ticks()` 冻结 `QEMU_CLOCK_VIRTUAL` (`qemu/system/cpu-timers.c:107-136`), `kvmclock` 同步全核 TSC 并调 `KVM_GET_CLOCK` (`qemu/hw/i386/kvm/clock.c:205-222`; 热迁移 `pre_save` 若原为运行态则重读一次 `KVM_GET_CLOCK` 计入停机传脏页耗时, `315-338`), `kvm-pit` 调 `KVM_GET_PIT2` 将 `count_load_time` 换算到虚拟时钟轴 (`hw/i386/kvm/i8254.c:103-167`). `vm_start` 调 `KVM_SET_CLOCK` + 全核 `KVM_KVMCLOCK_CTRL` + `KVM_SET_PIT2`. **教训**: QEMU 在 `vm_stop` 时不提取通用寄存器与 LAPIC (`vcpu_dirty` 惰性同步), 依赖 `vm_stopped` / `runstate_paused` 等可变布尔位, 导致 `-incoming -S` 下首次 `cont` 前查询 `info pit` 或二次迁移会用未初始化内核态覆盖刚迁入的正确 PIT/clock (`i8254.c:136`, `clock.c:333`).
  - **Cloud Hypervisor**: `pause` 仅捕获 `SavedClock` (补填 `KVM_CLOCK_REALTIME`), `snapshot` 时直接复用该 `SavedClock` 并用 `thread::scope` 并行提取每核寄存器 (`cloud-hypervisor/vmm/src/vm.rs:2847-2906,2966-3013`). 原地 `resume` 保留 `KVM_CLOCK_REALTIME` 让 `kvmclock` 随宿主墙钟与物理 TSC 一同前推; 快照恢复提供 `Preserve` (剥离 `REALTIME`) 与默认 `Advance` (带 `REALTIME` 并同步前推所有 vCPU `KVM_VCPU_TSC_OFFSET` + 重写 `TSC_DEADLINE`) 两种模式 (`hypervisor/src/kvm/mod.rs:1179-1245`), 且每次 `resume` 全核调 `KVM_KVMCLOCK_CTRL` (忽略 `-EINVAL`). 因强制使用 `KVM_CAP_SPLIT_IRQCHIP` (用户态 IOAPIC, 无 `PIT2`), 天然无内核 PIT/IRQChip 竞态.
  - **Firecracker**: 原地 `Pause -> Resume` 仅在进入 `Paused` 时调 `KVM_KVMCLOCK_CTRL`, 不冻 `kvmclock` 也不调 `TSC_OFFSET` (恢复后单调时钟前跳暂停时长). `create_snapshot` 严格按 **`DeviceManager::save` (`prepare_save` 排空并经 `irqfd` 注中断 + `commit_dirty`) -> 每核 `save_state` -> VM `PIT2`/`CLOCK`/`IRQCHIP`** 顺序提取; 冷恢复按 **vCPU `restore_state` -> `KVM_VCPU_TSC_OFFSET` 多核对齐 -> VM `PIT2`/`CLOCK` (`clock_realtime` 可选 `0` 或 `REALTIME`)/`IRQCHIP` -> `DeviceManager::restore` (`VMGenID`/`VMClock` 最后注中断)** 执行 (`firecracker/src/vmm/src/lib.rs:590-627`, `builder.rs:588-649`). 对 `TSC_DEADLINE == 0` 做等于当前 `TSC` 的保守修补并拆至最后独立 chunk (`arch/x86_64/vcpu.rs:482-537`).
  - **crosvm**: `SuspendVm` 停 vCPU 时调 `KVM_KVMCLOCK_CTRL` 并立即 `KVM_GET_CLOCK` 缓存, `ResumeVm` 在启 vCPU 前最后一刻以 `flags = 0` 调 `KVM_SET_CLOCK` 抹除暂停时长 (`crosvm/vm_control/src/lib.rs:2310-2383`). **两处实锤问题**: (1) `do_snapshot` 直接拍 `Running` VM 时漏调 `get_pvclock()`, 写出 `pvclock = None` 致冷恢复丢失 `kvmclock` (`vm_control/src/lib.rs:2566-2621`); (2) 暂停态按需 `KVM_GET_*` 因实时读 TSC/LAPIC/PIT 导致连续两次快照字节不一致 (`e2e_tests/tests/suspend_resume.rs:26-42`). 另外贡献了 Linux 4.11..6.5.11 Intel APICv 下 `KVM_SET_LAPIC` 清空 PIR 丢待决 IRR 向量的 `KVM_SIGNAL_MSI` 重注补丁 (`devices/src/irqchip/kvm/x86_64.rs:80-101`).
  - **本仓现状**: `crates/vmm/src/kvm/vm.rs:81-95` 使用内核态 `KVM_CREATE_IRQCHIP` + `KVM_CREATE_PIT2`; `docs/kvm-boot-ordering.md:155-175` 与 `docs/drafts/snapshot.md:28-50` 已草拟提取与恢复序.
- **Linux KVM 约束**:
  - **`KVM_GET_*` 副作用审计 (`linux/arch/x86/kvm/x86.c`, `regs.c`, `lapic.c`)**:
    1. `KVM_GET_MP_STATE` (`x86.c:9086-9110`) 调 `kvm_apic_accept_events` 消化待决 `INIT`/`SIPI` 并**当场改写 `CS:RIP` 与 `mp_state`**, 必须在单核所有其他 `GET` 之前最先调用, 且原地 `Resume` 幂等安全;
    2. `KVM_GET_SREGS` (`regs.c:476`) 与 `KVM_GET_VCPU_EVENTS` (`x86.c:2981`) 在**未启用 `KVM_CAP_EXCEPTION_PAYLOAD`** 时会提前把待决 `#PF`/`#DB` payload 刷入 `CR2`/`DR6` 并清标志 -- **在创建 VM 时默认开启 `KVM_CAP_EXCEPTION_PAYLOAD` 即可彻底消除该副作用**;
    3. `KVM_GET_LAPIC` (`x86.c:2708`) 调 `sync_pir_to_irr`、以及 `KVM_GET_VCPU_EVENTS` 调 `process_nmi`/`process_smi`, 均与下次 `vcpu_enter_guest` 幂等, 原地不调 `KVM_SET_*` 直接 `Resume` 完全安全;
    4. 跨物理核代调 vCPU ioctl 会触发 `vcpu_load` 跨核 IPI 迁移 VMCS 并提前结算 `hv_timer` (`x86.c:2590-2624`), 由各已停靠 vCPU 线程在本地物理核自行提取 `FrozenVcpuState` 最优.
  - **时钟与定时器内核事实 (`x86.c:1676-1733,4357-4401`, `lapic.c:2040-2241`, `i8254.c:240-400,677-708`)**:
    1. `KVM_SET_CLOCK` 仅识别 `KVM_CLOCK_REALTIME` (置位则加宿主机挂钟差值, 清零则精确冻结在保存值); `KVM_KVMCLOCK_CTRL` 在 guest 未激活 pvclock 时返回 `-EINVAL` (须忽略).
    2. 内核 LAPIC `Periodic` 定时器通过钳位 `target_expiration = now` 与单槽 `pending = 1` 保证恢复后**至多触发 1 次, 绝无中断风暴**; `TSC_DEADLINE` 在停靠期未注入 `IRR` 前不清除 MSR 值, 但若原地 `Pause -> Resume` 不平移 `KVM_VCPU_TSC_OFFSET`, 物理 `RDTSC` 仍会继续流逝使远期 deadline 提前触发.
    3. **内核 `PIT2` 两大陷阱**: (a) 停靠期间后台 `hrtimer` 与 `kvm-pit/<pid>` 内核线程**完全不停**, 周期模式下既会在停靠期异步调 `kvm_set_irq` 篡改 PIC/IOAPIC/LAPIC `irr` (破坏 Stage 2 快照一致性!), 又会无上限累加 `ps->pending` 在原地 `Resume` 时倾泻数千次 IRQ 0 风暴; (b) `kvm_pit_state2` 不记录 one-shot (`mode == 0`, Linux 切走时钟源后的常态) 是否早已到期停止, `KVM_SET_PIT2` 会无条件重启新 `hrtimer` 伪造一次 GSI 0 中断! 唯独 `mode = 0xff` 会触发 `destroy_pit_timer` 彻底停表并排空 `kvm-pit` 线程 (`i8254.c:398-400,628-642`).
  - **冷恢复 `KVM_SET_*` 两处新发现硬依赖 (`lapic.c:2108-2119,2749-2759`, `msrs.c:1242-1273,1666-1679`)**:
    1. `MSR_IA32_TSC_DEADLINE` 写入当场按此刻 `l1_tsc_offset` 换算宿主 `hrtimer`, 必须在 `KVM_SET_LAPIC` **以及多核 `KVM_VCPU_TSC_OFFSET` 对齐全部完成之后**再写入;
    2. `MSR_KVM_WALL_CLOCK_NEW` 写入当场按此刻 `get_kvmclock_ns(kvm)` 计算启动纪元并直接写进 guest RAM, 随后的 `KVM_SET_CLOCK` 不会重写该内存! 因此**必须在 `KVM_SET_CLOCK` 恢复完 `kvmclock_offset` 之后, 再写入非零 `MSR_KVM_WALL_CLOCK*`** (修正 `docs/kvm-boot-ordering.md:164-169` 与 `docs/drafts/snapshot.md:45`).
- **对我们的含义**:
  - **推荐进入 `Paused` 即在 Stage 2 一次性提取纯数据 `FrozenKvmState`**: 既然内核审计证实开启 `KVM_CAP_EXCEPTION_PAYLOAD` 后全套 `KVM_GET_*` 对原地 `Resume` 完全安全无害, 在进入 `Paused` 时一次性按严格序提取并冻结状态, 可令 `PausedGuest` 成为**零 ioctl、字节级幂等**的纯数据快照/移交源, 从构造上消灭 QEMU `-incoming -S` 与 crosvm `do_snapshot` 的整类缺陷.
  - **固化两轮式 Phase 6 恢复序**: 将 `MSR_KVM_WALL_CLOCK*` 与 `MSR_IA32_TSC_DEADLINE` (+ `KVM_SET_VCPU_EVENTS`) 拆入多核 `KVM_VCPU_TSC_OFFSET` 对齐与 `KVM_SET_CLOCK` 之后的每核第二轮收尾 (详见 `lifecycle-survey/linux-kvm.md` §3.4).
- **待决项 / M1 探针验证点**:
  - 原地 `Pause -> Resume` 是否同步回写 `KVM_VCPU_TSC_OFFSET` 扣除暂停期物理 TSC 流逝 (使 `RDTSC`、`TSC_DEADLINE` 与冻结的 `kvmclock` 完全一致), 以及内核 `PIT2` 的处理策略 (基线是否保留 `PIT2` 并在 `Paused` 期停表/修正, 或评估 `SPLIT_IRQCHIP`), 在 **D3** 与 `lifelab` **L2** 中核验确定.

---

### Q4 四类操作的并发交互、抢占合流 (`Confluence`) 与超时策略

- **各实现做法**:
  - **QEMU**: 靠全局 BQL 串行化 QMP 命令; 异步请求塞入全局单槽标量 (`shutdown_requested`、`vmstop_requested`), 并发到达直接后写覆盖先写丢失原因 (`qemu/system/runstate.c:295-300,960,976`); 异步块错误 `blk_error_action` 与管控 `cont` 竞态甚至被迫在 `vm_prepare_start` 中凭空伪造一对 `STOP`+`RESUME` 事件 (`runstate.c:494-509`).
  - **Cloud Hypervisor**: `VmOwnership::Migration` 通过 `take_owned_or` 把 `Vm` 按值搬给 `MigrationWorker`, 自然使主线程上一切冲突写操作因拿不到 `Owned` 返回 `409 Conflict` (`cloud-hypervisor/vmm/src/lib.rs:3403-3576`). 但完全缺失迁移期间对 `SIGTERM`、`GuestExit`、`Reset` 的抢占合流 (三处 `TODO`, 收到 `SIGTERM` 竟报错退出主循环并卡在 `MigrationWorkerHandle::drop` 傻等迁移跑完, `lib.rs:2306-2341`). `vm.power-button` 为无状态 SCI 脉冲, 无超时升级 (`vm.rs:2710-2732`).
  - **Firecracker**: 单线程阻塞式逐条消费 API 请求, 无并发运行期操作; `SendCtrlAltDel` 注入 i8042 扫描码后立即返回 `204`, 无宿主超时升级 (`firecracker/src/vmm/src/lib.rs:551-586`).
  - **crosvm**: `run_control` 同步阻塞执行大多数 `VmRequest`, 历史上因锁反转死锁被迫拆出 `pci_root`、`irq_handler`、`vm_memory_handler`、`device_control` 四个辅助线程 (`crosvm/src/crosvm/sys/linux.rs:2525-2533,4168-4208`). `--force-s2idle` 派生后台线程等 guest 睡眠 15s 期间主循环无任何准入保护, 可被任意命令重入撕裂 (`linux.rs:3006-3044`); vCPU 主动退出与 `Snapshot` 碰撞甚至触发 `panic!("Attempt to snapshot while exiting.")` (`vm_control/src/lib.rs:1959-1961`).
  - **本仓现状**: `docs/lifecycle.md` §3-§4 已定义整机互斥级 (`Guest::Busy`)、领域级 (`Memory::Retiring`、`Device::Resetting`)、等待 guest (`GracefulShutdown`)、可中止导出 (`Exporting`) 四类并发规则与 `ShutdownWithStrategy` 单调升级路径.
- **对我们的含义**:
  - **整机互斥级与领域级的正交收敛**: `Pause` / `ResetVm` 进入 `Guest::Busy(Pausing | Resetting)` 时无需粗暴回滚正在进行的 `memory` retire 或设备异步复位: 因为在 Stage 1 vCPU 停靠 + Worker 排空归还 `Core` 后, 全部客体内存租约自然归零且 QSBR 静默期立即满足, `crates/memory` 的在途 retire 可在微秒级自然推进至 `pending_retires == 0`!
  - **单调抢占吸收律 (`L3` & `L6`)**: `ShutdownVmm` (及 `PowerOffVm` 对 `Guest` 层) 拥有最高抢占权:
    1. 若当前处于 `Exporting`: 立即置取消令牌中止导出流, 回滚导出句柄;
    2. 若当前处于 `GracefulShutdown` Stage 1 倒计时: 取消定时器直接跳入 `Vmm::Stopping` (或 `ResetVm` 取消关机倒计时进入 `Busy(Resetting)`);
    3. 若当前处于 `Guest::Busy(Pausing | Resuming | Resetting)`: 挂起的原请求 (`ReplyToken`) 立即确定性回复 `Err(InterruptedByShutdown)`, 已停靠的执行体直接复用于 `Vmm::Stopping` (无需先恢复再关停), 未停靠的执行体继续等待退出直至 `AllExited` 或 `StoppingTimeout`.
- **待决项**:
  - 确认上述合流与中断错误语义, 并在 M3 `QuiesceAndStop.tla` 中用 TLC 穷尽交错验证, 见 §3.3 **D4**.

---

### Q5 `Owner` 析构分级、`Stopping` 收敛、`ExitFacts` 与 `ErrorHeld` / `Handover` 边界

- **各实现做法**:
  - **QEMU**: 正常退出 (`qemu_cleanup`) 排空并刷盘, **不 join vCPU 线程、不析构 QOM 设备树、不 `munmap` Guest RAM**, 直接 `exit(status)` 交内核回收地址空间 (避开了悬挂线程 UAF, 但 `pause`/`drain` 卡死时无超时逃生, `qemu/system/runstate.c:1138-1183`). 迁移/`cpr-transfer` 提交前调用 `bdrv_inactivate_all()` 刷完最后元数据、置 `BDRV_O_INACTIVE` 并释放 POSIX 文件写锁, 使提交后 `RUN_STATE_POSTMIGRATE` 退出时**零写盘、零触锁、零 `VFIO_IOMMU_UNMAP_DMA`** (`qemu/block.c:7051-7145`, `block/qcow2.c:2904-2906`); 提交前失败调 `migration_block_activate()` 重抢文件锁, 抢锁失败即识别目标端已实质提交并拒绝回滚 `vm_start` 防双写脑裂 (`migration/migration.c:3540-3564`)! 故障驻留拆为 `io-error` / `internal-error` / `guest-panicked` / `shutdown` 四态.
  - **Cloud Hypervisor**: **提供了最惨痛的 `Drop` 反面教材**: 热迁移提交后源端已释放磁盘锁、目标端已开始写盘 (`DIRTY = 1`), 源端丢弃 `Vm` 触发 `Drop for QcowMetadata` **在无锁状态下对共享文件执行 `sync_all()` 并覆写偏移 72 清零 `DIRTY` 位** (`cloud-hypervisor/block/src/formats/qcow/metadata.rs:416-430,568-572`)! 且释放锁后若快照/发送失败, 回滚 `resume` 漏调 `try_lock_disks()` 致无锁裸写 (`vmm/src/lib.rs:2193-2226`). 同时也有两项极佳正例: (1) `UringDataIo::drop` 排空在途 CQE 失败时调用 `mem::forget(mem::take(&mut self.in_flight))` 宁可泄漏缓冲也绝不在内核 DMA 未完时释放内存 (`uring_data_io.rs:260-306`); (2) 但因共用无载荷 `exit_evt`, vCPU 报错或 Worker panic 会打印 `"exited successfully"` 并以退出码 `0` 退出 (`main.rs:1129-1133`).
  - **Firecracker**: 停机拆解全藏在 `Vmm::drop` 及字段隐式 `Drop` 中 (`firecracker/src/vmm/src/lib.rs:907-932`): `VcpuHandle::drop` 等 1s 超时直接 `panic!` (`panic = "abort"`), **当场 `SIGABRT` 跳过 `VirtioBlock::drop`, 导致 `Writeback` 磁盘未刷盘丢数据** (`vstate/vcpu.rs:649-665`); 反过来 `WorkerHandle::finish` 无超时 `join()` 遇卡死存储则永久挂死 (`block/virtio/worker.rs:451-463`); 多核微秒级并发退出时先扫到的 `Ok` 会把后到的 `GenericError` 当杂散响应丢弃 (`lib.rs:957-978`, `vcpu.rs:660-662`).
  - **crosvm**: 刷盘 (`QcowFile::flush`) 与沙箱子进程同步 `Command::Shutdown` 均绑在 `Drop` 上且全程无超时 `join` (`crosvm/devices/device_virtio_block/src/asynchronous.rs:1099-1108`, `proxy.rs:655-659`). `sys::cleanup` 回收残留子进程 1s 超时后调 `kill_process_group()` 向本进程组发 `SIGKILL`, 连主进程自己一起杀死导致计算好的 `ExitState` 退出码丢失 (`src/sys/linux/main.rs:38-78`); `VmRequest::Exit` 与 `ChildSignal` 分支漏查 `pvpanic_code` 吞没 guest panic 事实 (`linux.rs:4341-4360,4455-4458,4517-4519`). 正常退出遵守 "先关 `vm_fd` 后 `munmap` `guest_mem`" 字段析构序以规避逐槽拆 EPT 悬崖 (`hypervisor/src/kvm/mod.rs:324-332`).
  - **本仓现状**: `crates/memory` 中 `HostMemory::drop` 执行 `munmap`, 其安全前置契约要求所有持裸 HVA 的 vCPU / Worker 已退出; `docs/lifecycle.md` 已提出 `ExitFacts` 并半格、`StoppingTimeout` 与 `ErrorHeld`.
- **对我们的含义**:
  - **确立 `Owner` 无副作用 `Drop` 铁律 (证实 H3 + L1)**:
    1. 所有 `Owner` 类型的 `Drop` **严禁刷盘/改写后端文件元数据、严禁重置可跨进程共享的外部硬件态、严禁 `unlink` 外部可见路径、严禁无超时阻塞 `join` 或 `panic!`**; `Drop` 只允许做纯本地句柄关闭 (`close(fd)`) 与非阻塞停机信号通知.
    2. 离开 `Vmm::Owned` 必须经由按值消耗 `Owned` 的三条显式互斥路径分流:
       - `into_stopping(self)` (本机停机): 踢停 vCPU -> 排空并**显式 flush/fsync** 可写存储后端、释放文件锁 -> 有界超时等待线程退出;
       - `commit_handover(self, proof)` (热升级/迁移提交点之后): 提交前已完成刷盘与锁释放 (若提交前失败必须重获文件锁成功才允许回滚恢复, 借鉴 QEMU 防脑裂栅栏), 提交后按值拆出移交 fd, 其余本地句柄直接静默 `Drop` 关闭;
       - `into_error_held(self, facts)` (开启 `error_hold` 命中不可恢复故障): 仅发非阻塞踢停信号冻结 vCPU 与宿主写入, 原地保留 `HostMemory`、`KvmVm`、`KvmVcpu` 与日志现场, 仅准入只读查询与 `ShutdownVmm` (收到 `ShutdownVmm` 后再转入 `Stopping`).
  - **`AllExited` 证明门控 `HostMemory` 释放 (落实 L4)**:
    - 若在停机超时预算内收齐全部 vCPU 与 Worker `JoinHandle`, 签发不可伪造的 `AllExited` 证明: 先丢弃设备与 `KvmVm` (`close(vm_fd)` 批量销毁内核页表), 最后凭 `AllExited` 显式释放 `HostMemory` (`munmap`).
    - 若某线程卡在内核 D 态触发 `StoppingTimeout` (未能获得 `AllExited`), **严禁调用 `munmap` 释放 `HostMemory`** (借鉴 QEMU 不盲目 `munmap` 与 CH `UringDataIo` `mem::forget` 思想), 记录 `FaultFact::StoppingTimeout` 后直接结束 `vmm-main` 与主进程, 交由 Linux 内核在进程退出时原子回收残留线程与 `mm_struct`, 100% 杜绝悬挂线程 UAF/SIGSEGV!
  - **`ExitFacts` 有限并半格 (落实 L5)**: 用结构化位集/集合分面记录 `host_triggers` (`ApiShutdown` / `Signal(SIGINT|SIGTERM|SIGHUP)` / `GracefulTimeout`)、`guest_events` (`PowerOff` / `Reboot` / `TripleFault` / `Panic`) 与 `faults` (`VcpuRunError` / `WorkerFault` / `InternalFault` / `StoppingTimeout`), `merge` 满足交换律、结合律、幂等律; `should_error_hold` 仅在 `policy.error_hold && !facts.faults.is_empty() && !facts.has_force_host_stop()` 时为真; `derive_exit_code` 按 `faults (非 0 分类码) > guest panic/crash > 正常停机/重启 (0)` 唯一确定, 永不出现 CH/Firecracker/crosvm 的吞错误码现象.
- **待决项**:
  - 评审确认 `Owner` `Drop` 铁律、`StoppingTimeout` 放弃 `munmap` 策略及 `ExitFacts` 退出码分级, 见 §3.3 **D5**.

---

### Q6 硬复位 (`ResetVm` 与 Guest 触发重启) 的边界与资源复用

- **各实现做法**:
  - **QEMU**: 默认 `REBOOT_ACTION_RESET` (`-no-reboot` 改关机, 甚至把宿主 QMP `system_reset` 一并拦截转为关机, `qemu/system/runstate.c:869-883`). 原地硬复位完全复用 `vmfd`、`vcpu_fd`、`RAMBlock` 与磁盘/网络/字符后端 fd, 执行三阶段 `Resettable` 协议并重装 ROM/内核 (`runstate.c:679-745`, `hw/i386/pc.c:1653-1668`). 为遵守 Virtio 1.4 "`virtio-mem` 设备级复位不得拔除已插内存块", 专门将 `VirtioDeviceClass::reset` 置空而独立注册 `VirtioMemSystemReset` 仅响应 `RESET_TYPE_COLD` (`hw/virtio/virtio-mem.c:1648-1655,1690-1734`).
  - **Cloud Hypervisor**: 默认 `GuestResetAction::ResetVm` (可选 `ExitVmm` / `ShutdownVm`, `cloud-hypervisor/vmm/src/lib.rs:730-739,2311-2328`). 但 `Vmm::vm_reboot` **并非原地复用 KVM 实例**, 而是彻底 `shutdown` + 析构旧 `Vm` 再重建新 `Vm` (仅跨重启保留 `Vmm` 持有的宿主 console socket/TCP listener 以免沙箱内重 bind 失败, `lib.rs:2721-2785`).
  - **Firecracker / crosvm**: 均严格采用 **"单进程单生命周期 (`RebootPolicy::Exit`)"**, 不提供 `ResetVm` API, guest 复位直接走正常停机退出进程 (Firecracker `i8042` 返 `0`、x86 triple fault 返 `1`; crosvm `0xcf9`/`i8042`/`SYSTEM_EVENT_RESET` 返 `ExitState::Reset = 32`、triple fault 返 `0`), 交由上层编排器拉起干净新进程.
- **Linux KVM 约束**:
  - x86 KVM **不产生 `KVM_SYSTEM_EVENT_SHUTDOWN`**, `KVM_SYSTEM_EVENT_RESET`/`CRASH` 仅在启用 Hyper-V MSR 模拟时才会产生 (`linux/arch/x86/kvm/hyperv.c:1473-1494`); 常规 guest 关机与重启均表现为普通 PIO/MMIO (`ACPI PM1_CNT`、`RESET_REG`、`0xcf9`、`i8042 0xfe`) 或 triple fault (`KVM_EXIT_SHUTDOWN`, 注意 AMD SVM 在 `KVM_EXIT_SHUTDOWN` 返回前会由内核先把该核寄存器重置为 `0xfff0` INIT 态, 而 Intel VMX 保留故障现场, `svm/svm.c:2227-2246`).
  - **x86 KVM 无任何 VM 或 vCPU reset ioctl**, 且 `IRQCHIP` 与 `PIT2` 不可销毁重建 (`x86.c:4461-4463,4512-4514`). 若复用同一 `VmFd` + `VcpuFd` 做原地 `ResetVm`, 用户态必须手工执行 **12 项清理** (详见 `lifecycle-survey/linux-kvm.md` §3.2): 包括先收敛完所有 `complete_userspace_io`、解绑全部动态 `ioeventfd`/`irqfd`、**在 `KVM_SET_IRQCHIP` 前显式调 `KVM_IRQ_LINE(level=0)` 拉低位于 UAPI 结构体外的 `irq_states` 残留线电平**、向 `PIT2` 写 `mode = 0xff` 停表、重置默认 GSI 路由与 `kvmclock`、以及**显式向全部 `MSR_KVM_SYSTEM_TIME_NEW` / `STEAL_TIME` / `ASYNC_PF_EN` / `PV_EOI_EN` / `WALL_CLOCK_NEW` 写 `0`** (否则首次 `vcpu_put`/`KVM_RUN` 内核会往旧 GPA 写数据直接破坏新装入的内核镜像!), 并把 AP 的 `MP_STATE` 重置回 `KVM_MP_STATE_UNINITIALIZED`.
- **对我们的含义**:
  - **清晰的架构权衡**: 在微虚拟机与云原生沙箱定位下 (`docs/scope.md`), Firecracker / crosvm 的 **`RebootPolicy::Exit` 作为默认策略**拥有巨大的安全与简洁性优势 (零残留内核态泄漏风险、与严格单向收紧的 seccomp/沙箱天然契合); 同时若需要支持宿主控制面 `ResetVm` 或可选 `RebootPolicy::Reset`:
    1. 必须将 guest 内部触发的 `RebootPolicy` 与宿主显式 `ResetVm` 策略解耦 (避免 QEMU `-no-reboot` 误拦宿主命令);
    2. 设备模型必须显式分离 `TransportReset` (guest 写 Virtio status `0`, 如 `virtio-mem` 保留已插块) 与 `SystemReset` (整机冷复位);
    3. 若实现原地 `ResetVm`, 必须将 `linux-kvm.md` §3.2 的手工清理清单封装为 `KvmVm` / `KvmVcpu` 的类型化复位方法并用 `lifelab` **L6** 逐项验证 (或者评估基线 0.1 先支持 `RebootPolicy::Exit`, 将原地 `ResetVm` 作为可验证演进项).
- **待决项**:
  - 基线 0.1 对 guest 重启的默认策略及是否立即纳入原地 `ResetVm`, 见 §3.3 **D6**.

---

### Q7 构建与冷恢复流水线 (`Configuring -> Owned` 与 `Importing -> Owned`) 及失败隔离

- **各实现做法**:
  - **Cloud Hypervisor**: `vm_create` 与 `vm_boot` 直接原地修改 `self.vm_config` 与 `self.vm`, 半途失败不回滚, 留下半成品 `VmState::Created` 阻塞后续重试 (`cloud-hypervisor/vmm/src/lib.rs:2490-2502,2566-2568`).
  - **Firecracker**: 冷启动 `build_microvm_for_boot` 失败虽留在 `Preboot` 允许重试, 但因借用 `&mut EventManager` 与 `&VmResources` 原地添加订阅者并提前 `spawn_worker`, 重试会残留僵尸订阅者与 `blk_worker` 线程 (`firecracker/src/vmm/src/builder.rs:830-834`, `device_manager/mmio.rs:237`); `LoadSnapshot` 失败则直接置 `fatal_error` 退出进程 (`rpc_interface.rs:755-758`).
  - **QEMU `cpr-transfer`**: 目标端在创建任何设备前先收齐全部 `SCM_RIGHTS` fd 建表, 设备构造期按名查找复用移交 fd (`qemu/system/vl.c:3810-3815`, `migration/cpr.c:204-217`).
  - **本仓现状**: 已具备 `KvmVm<NoIrqchip>` -> `KvmVm<IrqchipReady>` typestate (`crates/vmm/src/kvm/vm.rs:25-96`)、`docs/kvm-boot-ordering.md` 七阶段偏序、以及 `crates/memory::validate_restore` 纯校验签发 `ValidatedRestore` 证明.
- **Linux KVM 约束**:
  - 见 `docs/kvm-boot-ordering.md` (Linux 6.18+ `NoIrqchip` 集中注册初始 memslot 规避 `1-3 jiffies` SRCU 延迟, `create_irqchip` 与 `create_vcpu(0)` 之间安插内核加载/后端打开掩盖首个 vCPU 的 APIC access page SRCU 等待) 及上文 Q3 新增的两项修正: (1) `KvmVm<NoIrqchip>::create` 默认启用 `KVM_CAP_EXCEPTION_PAYLOAD`; (2) 冷恢复 Phase 6 改为两轮写 MSR (`KVM_SET_CLOCK` 早于 `MSR_KVM_WALL_CLOCK*`, 多核 `TSC_OFFSET` 对齐早于 `MSR_IA32_TSC_DEADLINE`).
- **对我们的含义**:
  - **失败零污染铁律 (落实 L7)**: `Configuring` 仅累积不可变/纯数据配置草稿 `VmSpecDraft`, **绝不提前打开设备线程或向主循环注册订阅者**. 收到 `Build` / `Start` 时:
    1. 先跑纯函数 `VmSpecDraft::validate() -> Result<ValidatedVmSpec, ConfigError>`;
    2. 在独立的局部构造函数 `assemble_cold(spec: &ValidatedVmSpec) -> Result<PausedGuestOwners, BuildError>` 中按 typestate 偏序构造全部局部 `Owner` (最后一步才加排他磁盘锁与 spawn 停靠态 vCPU/Worker 线程);
    3. 若任一步返回 `Err`, 所有已构造的局部 `Owner` 按逆序原地 `Drop` (因尚未发生外部移交, 纯本地关闭句柄 + 停未运行线程即可干净回收), `Vmm` 状态原封不动保持 `Configuring`, 客户端可安全修正配置重试或发 `ShutdownVmm`!
    4. `Importing` (快照冷恢复 / `Handover` 接收) 同理先经纯校验 (`ValidatedRestore` 等) 再局部按值组装为 `Owned { guest: Guest::Paused }`, 组装失败干净释放局部资源并返回明确错误.

---

### Q8 进程外壳、信号、Seccomp 与事件循环拓扑 (`main` / `api-server` / `vmm-main`)

- **各实现做法**:
  - **信号处理**: Firecracker 与 crosvm (Linux) **均未注册 `SIGTERM`/`SIGINT` 处理器**, 收到信号直接按 `SIG_DFL` 裸死, 导致 `Writeback`/qcow2 磁盘漏刷盘、终端回显损坏及 socket 残留 (`firecracker/src/vmm/src/signal_handler.rs:157-171`, `crosvm/src/crosvm/sys/linux.rs:2131-2134,3867-3869`); Cloud Hypervisor 用专属信号线程处理 `SIGTERM`/`SIGINT` 但漏了 `SIGHUP` (`cloud-hypervisor/vmm/src/lib.rs:832-921`); QEMU 异步信号处理器非信号安全地调 BH 且连续信号仅有幂等无升级语义 (`qemu/system/runstate.c:951-963`).
  - **控制面退出应答与 Socket 清理**: QEMU (`monitor_cleanup` 排空协程 + `monitor_flush`), Cloud Hypervisor (`http_api_graceful_shutdown` + `flush_outgoing_writes`), Firecracker (`api_kill_switch` + `flush_outgoing_writes`) 与 crosvm (同步 `SOCK_SEQPACKET` `sendmsg`) **四大 VMM 全部保证了触发退出的控制命令 100% 收到完整响应后再关闭进程**! Socket 清理上, Cloud Hypervisor 的 **`LockedUnixListener` (`cloud-hypervisor/vmm/src/locked_unix_listener.rs:75-143`)** 通过伴生 `<path>.lock` 排他锁门控 `unlink` (且 `--api-socket fd=N` 时不建锁不 unlink), 彻底消除了热升级双实例误删新 socket 的隐患.
  - **Seccomp 安装时机**: Firecracker 4 角色 (`api`/`vcpu`/`blk_worker`/`vmm`) 在线程本地初始化 (`epoll_create1`/`sigaction`) 完成后、`KVM_RUN` 或外部字节进入前各自安装窄白名单 (唯独 `Preboot` 期主线程裸跑, `firecracker/src/firecracker/src/api_server_adapter.rs:264-269`); Cloud Hypervisor 则踩了两大坑: (1) `vmm` 线程过早安装 seccomp 后再 spawn 所有子线程, 因 BPF 父子叠加被迫在 `vmm` filter 中放行全量 `clone`/`KVM_RUN`/`io_uring` (`cloud-hypervisor/vmm/src/lib.rs:527-529`); (2) vCPU 同步跑设备代码致 `vcpu` filter 被迫放行 `openat`/`unlink`/`sendmsg` (`seccomp_filters.rs:998-1066`).
  - **本仓现状审查**:
    1. `crates/hyper-uds/src/server.rs:35-59,95-120`: `ApiServer::graceful_shutdown` 触发后已停止 `accept` 并等待所有活跃连接协程执行完 `response.await` 与 `connection.send(&body).await` (含 `SCM_RIGHTS` fd), 收尾刷空基础良好!
    2. **四处待补缺口**: (a) `crates/api/src/helpers/reply.rs:7` 的 `Reply<T>` 无 `Drop` 守卫, 若请求被意外丢弃客户端只会收到笼统 `500 Disconnected`; (b) `src/api_server/mod.rs:73-78` 的 `RemoveApiSockGuard` 无锁无条件 `remove_file`; (c) `src/init.rs:111-126` 未忽略 `SIGPIPE`、未处理 `SIGHUP`, 且 `SIGINT`/`SIGTERM` 只 `select!` 一次即退出信号任务; (d) `crates/vmm/src/vmm_server.rs:13,26` 的 `VmmRequest` 通道目前为 `mpsc::unbounded_channel`.
- **对我们的含义**:
  - **持续信号流与单调升级**: `init::setup_signal_handlers` 启动早期显式设 `SIGPIPE = SIG_IGN`, 并将 `SIGINT`、`SIGTERM`、`SIGHUP` 合并为**持续消费的信号事件流**转发给 `vmm-main`:
    - 第 1 次信号: 若配置了优雅关机策略且 Guest 正在运行则进入 `GracefulShutdown` (否则直接进入 `Vmm::Stopping`), 若处于 `ErrorHeld` 则解除驻留进入 `Vmm::Stopping`;
    - 第 2 次信号 (当已在 `GracefulShutdown` 倒计时中): 立即升级跳过等待进入 `Vmm::Stopping`; (若已在 `Stopping` 中则保持幂等由 `StoppingTimeout` 有界兜底).
  - **线性 `ReplyToken` + 伴生锁 `ApiSockGuard` (证实 H5 + L6)**: 为 `Reply<T>` 增加线性必回语义 (debug 下未显式 `reply` 即 drop 触发断言, 生产兜底回复结构化 `VmmShuttingDown` 错误); 借鉴 CH `LockedUnixListener` 用锁或显式所有权门控 UDS `unlink`, 支持热升级 fd 移交时零误删.
  - **单线程同步决策循环与有界背压 (证实 H2)**: `vmm-main` 只在顶层 `tokio::select!` 等待事件源, 状态决策 `step(&state, event)` 纯同步无 `.await` 完成; 将 `VmmRequest` 改为有界通道 (容量与 `hyper-uds` `max_connections` 匹配, API 层满载快速返 `503`), `VcpuSlowExit` 通道容量设为 `>= max_vcpus` (每核至多 1 条在途慢路径, 构造上永不阻塞 vCPU 发送), `WorkerEvent` 容量按设备队列上界静态配额, 彻底杜绝通道反向背压死锁.
  - **Seccomp 零继承膨胀拓扑**: 因为我们的慢路径设备逻辑在 `vmm-main` 而非 `vcpu` 执行, `vcpu` 线程可拥有极致的最小白名单 (`KVM_RUN` + `futex`/`read`/`write`/`rt_sigreturn`/`exit`); `api-server`、`vcpu`、`device-worker` 均在各自线程完成本地 fd/信号/`io_uring` 初始化后安装专属 BPF; `vmm-main` 在进入 `Owned` (所有常驻 vCPU 与 Worker 线程已 spawn 完毕) 时安装运行期 BPF (或在未来需要动态 spawn 线程时使用独立单线程 spawner, 避开 CH 的父子 BPF 叠加陷阱).

---

### Q9 形式化与可验证切分

结合四大实现的正反经验与 `crates/memory` 已验证的方法论, 生命周期子系统切分为职责正交的三层:

| 层次 | 包含内容 | 明确排除内容 | 验证手段 |
| :--- | :--- | :--- | :--- |
| **1. 纯决策层** (`crates/vmm/src/decision/`) | `StateSummary` (`Vmm` + `Guest` + 活跃正交挂起项计数/标志)、全量准入纯函数 `admit(state, op)`、事件推进 `step(state, fact) -> Transition`、抢占合流规则、`ShutdownStrategy` 升级状态机、`ExitFacts` 有限并半格 (`merge` / `should_error_hold` / `derive_exit_code`)、`VmSpec` 纯静态校验 | 零 I/O、零 `Mutex`/原子操作、零系统时钟读取 (超时以 `Fact::Timeout` 输入)、零 `dyn Trait` | 单元测试 + `proptest` 穷尽代数性质 (`ExitFacts` 交换/结合/幂等律、`ShutdownVmm` 单调吸收性、准入表无遗漏); 保持简单枚举与控制流供后续接入 Kani / Verus |
| **2. 并发与移交协议层** (`docs/specs/lifecycle/`) | (a) `QuiesceAndStop.tla`: `vmm-main` + `N` vCPU (含多段 `complete_userspace_io` 循环与 `-EINTR`) + 常驻 Worker (`Core` 按值借还与异步复位) + `memory` retire 计数在并发 `Pause`/`Resume`/`ResetVm`/`ShutdownVmm`/超时下的收敛协议; (b) `HandoverCommit.tla`: 源 `Exporting` 与目标 `Importing` 跨套接字移交后端 fd 及共享盘锁的提交/回滚协议 | 具体 x86 寄存器位域与 HTTP 序列化细节 | **先于生产外壳代码**用 TLA+ 建模并通过 TLC 穷尽模型检验安全性 (`L1`-`L4`, `L6`) 与公平性下的无死锁活性 |
| **3. 外壳副作用层** (`crates/vmm/src/{state,vcpu}` + `src/`) | `Vmm` / `Guest` / `Owner` / `Proof` (`AllParked`, `AllExited`, `HandoverCommitted`) typestate 封装、`KvmVm`/`KvmVcpu` 两轮提取与恢复偏序封装、无副作用 `Drop` 守卫、`vmm-main` 单线程顶层 `select!` 循环、持续信号流与 UDS 退出刷空握手 | 分散在 handler 中的 `if state == ...` 状态判断与隐式 `Drop` 刷盘 | `lifelab` L1-L7 真实 `/dev/kvm`、多线程、信号与 `SCM_RIGHTS` 自动化压力测试 + 编译期线性类型/生命周期检查 |

---

## 3. 跨实现真实缺陷清单与 M0 决策门建议

### 3.1 调研捕获的跨实现真实缺陷对照 (设计防线映射)

| 编号 | 来源实现与精确位置 | 真实缺陷 / 死锁 / 数据损坏现象 | 本项目对应的构造级防线 |
| :--- | :--- | :--- | :--- |
| B1 | Cloud Hypervisor `block/src/formats/qcow/metadata.rs:416-430,568-572` | 热迁移提交后源端已放盘锁、目标端已写盘 (`DIRTY=1`), 源端析构 `Vm` 触发 `QcowMetadata::drop` 无锁刷盘并覆写清零共享盘 `DIRTY` 位! | **L1 + H3**: `Owner` 的 `Drop` 严禁刷盘或写元数据; 刷盘仅在 `into_stopping` 显式执行, `commit_handover` 后源端在类型上丧失刷盘能力. |
| B2 | Cloud Hypervisor `vmm/src/lib.rs:1867,2193-2226` | 迁移提交前提前 `release_disk_locks()`, 若随后快照或发送失败, 回滚 `resume` 忘记重新加锁, 源 VM 无锁裸奔写盘. | **L1 + `HandoverCommit.tla`**: 回滚恢复 `Running` 前必须重获排他后端锁并签发证明; 抢锁失败则识别脑裂拒绝恢复 (借鉴 QEMU `migration.c:3543-3564`). |
| B3 | Cloud Hypervisor `virtio-devices/src/transport/pci_device.rs:1333-1344`, `cpu.rs:2784-2788` | vCPU 写 `DRIVER_OK` 阻塞于 `Barrier::new(2)` 与 `CpuManager::pause()` 互锁 1s 超时, 失败未回滚 `vcpus_pause_signalled=true`, 致 `VmState::Running` 而全核永久 park. | **L3 + H2**: 严禁 vCPU 跨线程 `Barrier`; 慢路径发消息由 `vmm-main` 在 `Busy(Pausing)` 顶层循环持续消费应答, 零阻塞互锁. |
| B4 | Cloud Hypervisor `devices/src/acpi.rs:89-110` | vCPU 写关机/复位端口在设备锁内死循环 `while !vcpus_kill_signalled`, 与 `pause` 及迁移死锁. | **L3**: 关机/复位端口作为普通慢路径退出交 `vmm-main` 记录事件并立即返回 vCPU, 由 `vmm-main` 统一发 kick 收敛. |
| B5 | Cloud Hypervisor `vmm/src/cpu.rs:1399-1405` | `immediate_exit` 收敛仅调单次 `KVM_RUN` 并假定返回 `Ignore`, 遇跨页/多段 MMIO 遗留半条指令或直接退出循环致 `pause` 永久死锁. | **L2 + H4 + L1 探针**: vCPU Stage 1 采用 `while` 收敛循环服务剩余 I/O 分片直至 `KVM_RUN` 真正返回 `Interrupted` (`-EINTR`). |
| B6 | Cloud Hypervisor `main.rs:1129-1133`, Firecracker `lib.rs:957-978`, crosvm `linux.rs:4341-4360,4517`, QEMU `runstate.c:960,976` | 四大 VMM 均存在并发退出原因覆盖或无载荷 `exit_evt` 复用: CH 在 Worker panic / vCPU 报错时打印成功并返回退出码 `0`; FC/crosvm/QEMU 并发退出吞掉 panic 或致命错误码. | **L5**: 单一 `ExitFacts` 有限并半格汇聚全部宿主触发器、guest 事件与故障事实, 只增不丢, 纯函数唯一推导 `ErrorHeld` 与退出码. |
| B7 | Firecracker `lib.rs:535-548`, `block/virtio/worker.rs:681-708` | `pause_vm` 不停多队列 `blk_worker` 线程也不排空单队列 `io_uring`, `VmState::Paused` 期间后台仍在改写 guest 内存; `LoadSnapshot(resume_vm: false)` 误入活跃 `epoll`. | **L2 (`AllParked`)**: 只有全核 `-EINTR` 停靠、全部 Worker 排空在途 `io_uring` 按值交回 `Core`、且 `pending_retires == 0` 后才可构造 `Guest::Paused`. |
| B8 | Firecracker `vstate/vcpu.rs:649-665` vs `block/virtio/worker.rs:451-463`, crosvm `sys/linux/main.rs:38-78` | FC `VcpuHandle::drop` 1s 超时 `panic!` (`abort`) 跳过 `VirtioBlock::drop` 丢 `Writeback` 刷盘, 而 `WorkerHandle` 无界 `join` 永久挂死; crosvm 超时 `killpg(SIGKILL)` 自杀丢退出码. | **L4**: `Stopping` 先显式刷盘再有界超时 join; 拿齐线程签发 `AllExited` 才 `munmap` `HostMemory`, 超时记 `StoppingTimeout` 跳过 `munmap` 正常返回退出码交内核回收 `mm_struct`. |
| B9 | Firecracker `signal_handler.rs:157-171`, crosvm `sys/linux.rs:2131-2134` | 均未捕获 `SIGTERM` / `SIGINT`, 默认信号直接杀进程导致漏刷盘、终端回显损坏与 socket 残留. | **Q8 外壳**: 显式忽略 `SIGPIPE`, 持续信号流捕获 `SIGINT`/`SIGTERM`/`SIGHUP` 驱动单调升级停机. |
| B10 | QEMU `hw/i386/kvm/i8254.c:136`, `clock.c:333` & crosvm `vm_control/src/lib.rs:2566-2621`, `suspend_resume.rs:26-42` | QEMU `-incoming -S` 因惰性布尔位未初始化在首次查询/迁移时覆写迁入 PIT/clock; crosvm 对运行态直接 `do_snapshot` 漏调 `GET_CLOCK` 致冷恢复丢时钟, 且暂停态多次快照字节不幂等. | **Q3 `FrozenKvmState`**: 统一冷启/恢复落地 `Paused`, 且每次进入 `Paused` 在 Stage 2 一次性提取全量纯数据 `FrozenKvmState`, 导出零 ioctl 且字节级幂等. |
| B11 | Cloud Hypervisor `lib.rs:2490-2502,2566-2568`, Firecracker `builder.rs:830-834` | 构建半途失败不回滚 `vm_config` / 半成品 `Vm` 或在共享 `EventManager` 上残留订阅者与后台线程, 污染后续重试. | **L7**: `Configuring` 纯数据草稿 + 按值局部组装 `PausedGuestOwners`, 失败局部逆序销毁, 零外部状态残留. |
| B12 | Linux KVM `i8254.c:248-283,387-400` (影响启用内核 `PIT2` 的 VMM) | `Paused` 期内核 `kvm-pit` 线程后台不停表, 既并发改写 IRQChip/LAPIC `irr` 又累加数千次 `pending` IRQ 0 风暴; `mode=0` 调 `KVM_SET_PIT2` 伪造虚假 one-shot 中断. | **L8 + L2 探针**: 见 §3.2 修正项 3 与决策项 **D3** (在 `Paused` 期以 `mode=0xff` 停表或审视 `PIT2` 必要性). |

### 3.2 对本仓既有文档与代码骨架的具体修正清单

1. **修正冷恢复 Phase 6 的 `MSR_KVM_WALL_CLOCK*` 与 `MSR_IA32_TSC_DEADLINE` 写入时机** (`docs/kvm-boot-ordering.md:158-170`、`docs/drafts/snapshot.md:44-49`):
   - 将单核 `KVM_SET_MSRS` 拆为两批, 改为: 各核第一批状态与普通 MSR (含 `MSR_IA32_TSC`, 扣下 `WALL_CLOCK*` 与 `TSC_DEADLINE`) -> 多核 `KVM_VCPU_TSC_OFFSET` 对齐 -> `KVM_SET_CLOCK` -> 各核第二批 (`MSR_KVM_WALL_CLOCK*`、`MSR_IA32_TSC_DEADLINE`) + `KVM_SET_VCPU_EVENTS`.
2. **补强 `KvmVm<NoIrqchip>::create` 默认开启 `KVM_CAP_EXCEPTION_PAYLOAD`** (`crates/vmm/src/kvm/vm.rs:50-62`):
   - 彻底消除 `KVM_GET_SREGS` / `KVM_GET_VCPU_EVENTS` 在存在待决 `#PF`/`#DB` 时提前改写 `CR2`/`DR6` 的历史 quirk 副作用.
3. **修正 `snapshot.md` §2 Stage 1 为多段 I/O `while` 收敛循环, 并解决内核 `PIT2` 静止期后台跳动问题** (`docs/drafts/snapshot.md:20-34`、`crates/vmm/src/kvm/vm.rs:81-95`):
   - Stage 1 明确循环服务慢路径分片直至 `KVM_RUN` 返回 `-EINTR`; Stage 2 针对 `PIT2` 验证停表/重置或替代方案 (`lifelab` L1/L2).
4. **补齐根包与 `api` 外壳四处缺口** (`crates/api/src/helpers/reply.rs`、`src/api_server/mod.rs`、`src/init.rs`、`crates/vmm/src/vmm_server.rs`):
   - 引入线性 `ReplyToken` 兜底、伴生文件锁或移交感知的 `ApiSockGuard`、`SIGPIPE` 忽略 + `SIGINT`/`SIGTERM`/`SIGHUP` 持续升级信号流、以及有界请求/慢路径通道.

### 3.3 M0 决策门建议 (待评审拍板)

> 决议记录 (2026-12-14): D1、D2、D3(a)、D4 (细化)、D5、D6 已决, D3(b)(c) 采用暂行方案并另开时钟专题, 详见 `docs/drafts/lifecycle-concurrency.md` §9.

以下 6 项在调研证据上已形成明确倾向, 请确认或调整后进入 M1/M2 (`lifelab` 探针) 与 M3 (TLA+ 规约与纯决策层):

1. **D1 (Q1 外部 API 状态与 `Build`/`Start` 取舍)**:
   - **建议**: 内部领域模型维持 `docs/lifecycle.md` (冷启动构建完成与冷恢复完成统一表示为 `Vmm::Owned { guest: Guest::Paused }` + `has_ever_run: bool`); 外部 `crates/api` 的 `VmState` 移除 `Built` 与常驻 `Stopped`, 定为 `Configuring | Importing | Running | Pausing | Paused | Resetting | Stopping | ErrorHeld` (终结原因通过进程退出报告/事件输出); 操作集**同时保留 `Build` 与 `Start`**: `Build` 将 `Configuring` 推进到 `Owned::Paused`, `Start` 在 `Configuring` 下执行一步式 `Build + Resume`、在 `Owned::Paused` 下执行唤醒 (与 `Resume` 同义或统一命名), 兼顾分步调试/预热与一步启动.
2. **D2 (Q2 `Paused` 静止边界与设备 Worker 驻留模式)**:
   - **建议**: 严格执行 `L2 (AllParked)` 真静止 (`Paused` 必须排空全部 `io_uring`/阻塞 I/O、归还全部 Worker `Core`、且 `memory` `pending_retires == 0`); Worker 采用 **"线程与 `io_uring` 跨 `Pause`/`Resume` 保持存活停靠、按值归还 `Core`, 仅在 `Stopping` / `Handover` 时退出线程"** 模式, 兼顾所有权安全、低唤醒延迟与严格线程级 seccomp.
3. **D3 (Q3 `FrozenKvmState` 提取时机、暂停时钟策略与 `PIT2`)**:
   - **建议**:
     - (a) 每次进入 `Guest::Paused` 均在 Stage 2 由各停靠 vCPU 本地提取 `FrozenVcpuState`、`vmm-main` 提取 VM 状态构成不可变 `FrozenKvmState`, 使快照导出与 `Handover` 序列化零 ioctl 且字节级幂等;
     - (b) 原地 `Pause -> Resume` 默认**冻结虚拟时间** (以清零 `KVM_CLOCK_REALTIME` 的 `KVM_SET_CLOCK` 扣除暂停期墙钟流逝 + 全核 `KVM_KVMCLOCK_CTRL`, 并在 `lifelab` L2 实测验证同步扣除 `KVM_VCPU_TSC_OFFSET` 以保持 `RDTSC` / `TSC_DEADLINE` 与 `kvmclock` 一致); 冷恢复支持可选的 `Freeze` (默认) 与 `AdvanceRealtime`;
     - (c) **关于内核 `PIT2`**: 鉴于 x86 PVH 直接引导现代 Linux 内核以及 `PIT2` 在 `Paused` / `KVM_SET_PIT2` 上的两处内核固有缺陷, 您倾向于 **(选项 i)** 基线保留 `KVM_CREATE_PIT2` 但在进入 `Paused` 时用 `mode = 0xff` 停表并在 L2 探针中做用户态快照状态修正, 还是 **(选项 ii)** 评估像 Cloud Hypervisor 一样直接采用 `KVM_CAP_SPLIT_IRQCHIP` (内核 LAPIC + 极简用户态 IOAPIC, 不建内核 PIC/`PIT2`, 同时顺带彻底消除 Linux 6.18+ `create_vcpu(0)` 的 SRCU 等待)?
4. **D4 (Q4 领域级变更收敛与关机单调抢占)**:
   - **建议**: `Pause` / `ResetVm` 不强制回滚在途 `memory` retire 或设备异步复位, 而是在 Stage 1 停妥 vCPU 与 Worker 归还 `Core` 后令其自然排空归零; `ShutdownVmm` 对一切状态 (`Configuring` / `Importing` / `Exporting` / `GracefulShutdown` / `Busy(*)` / `ErrorHeld`) 单调抢占合流, 被打断的挂起请求经线性 `ReplyToken` 确定性返回 `InterruptedByShutdown`.
5. **D5 (Q5 `Owner` 无副作用 `Drop` 铁律与 `StoppingTimeout` 内存安全)**:
   - **建议**: 确立 "`Owner::drop` 零刷盘、零共享硬件重置、零路径 `unlink`、零无界阻塞" 铁律, 通过 `into_stopping` / `commit_handover` / `into_error_held` 按值分流; `HostMemory` 显式 `munmap` 由 `AllExited` 证明门控, 若触发 `StoppingTimeout` 未收齐线程则故意跳过 `munmap` 直接退出进程交内核原子回收 `mm_struct`.
6. **D6 (Q6 Guest 重启策略与 `ResetVm` 范围)**:
   - **建议**: 在 `VmSpec` 中提供显式 `RebootPolicy { Exit (默认), Reset }`, 并与宿主显式 `ResetVm` API 解耦; 设备层显式分离传输级 `TransportReset` 与整机级 `SystemReset`. 请确认基线 `0.1` 是**仅先落地 `RebootPolicy::Exit`** (将原地 `ResetVm` 12 步内核清理留作 `0.2+` 扩展), 还是在本次生命周期主线中一并实现原地 `ResetVm` (+ `lifelab` L6)?

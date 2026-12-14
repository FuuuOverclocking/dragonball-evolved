# VMM 生命周期研究计划

> 状态: 研究计划 (2026-12-09). 输入基线为现有设计文档 `docs/lifecycle.md`、`docs/scope.md`、`docs/crates.md`、`docs/kvm-boot-ordering.md`, 现有切面草稿 `docs/drafts/threading.md`、`docs/drafts/snapshot.md`、`docs/drafts/virtio.md`、`docs/drafts/console.md`, 以及当前主线代码 (`src/`、`crates/api/`、`crates/vmm/`、`crates/memory/`).
>
> 方法论与内存子系统 (`docs/drafts/memory-research.md`) 保持一致: **对照调研 (M0) -> 试验台内核/并发探针与模型草案演进 (M1/M2) -> TLA+ 协议规约与纯决策层性质测试 (M3) -> 文档定稿与主线收敛 (M4)**. 未经源码核实与试验台探测的内核 ABI 假设不直接进入生产代码; 多线程静止收敛与多进程状态移交协议先写 TLA+ 规约并通过 TLC 检查, 再落生产实现.

## 1. 目标与非目标

**目标**: 在 `docs/lifecycle.md` 确立的核心框架 (纯数据 / `Owner` / `Proof` 三分类、`Vmm` 与 `Guest` 双层状态、无正常驻留 `Stopped`、四类操作划分、`ExitFacts` 并半格) 基础上, 补齐所有并发协议边界、资源析构语义与控制面契约细节, 使其:

- **满足 `docs/scope.md` 0.1 / 0.2 / 0.3 的演进约束**: 基线支撑 x86-64 PVH 冷启动、`Pause` / `Resume`、本地快照导出与冷恢复、协作/强制关机、局部故障就地隔离与按线程角色的 seccomp; 模型从第一天起容纳运行期动态变更 (`crates/memory` 异步 retire、异步设备复位、未来 PCI/CPU 热插拔)、可中止导出以及跨进程所有权移交 (`Handover` 热升级与未来 `Precopy`).
- **消除现有文档与代码骨架之间的张力**: 对齐 `crates/api` (`Build` / `Start`、`VmState` 中的 `Built` 与 `Stopped`、`HandoverState`)、`src/main.rs` + `src/api_server/` 进程收尾时序, 以及 `docs/drafts/snapshot.md` 中尚未实测的 KVM 静止假设.
- **建立可形式化验证的三层切分**: 明确哪些属于零 I/O 纯决策函数 (`proptest` 覆盖代数性质与准入不变量, 保持可接入 Kani / Verus 的简单控制流), 哪些属于跨线程/跨进程协议 (先由 TLA+ / TLC 穷尽交错), 哪些属于外壳 typestate 与 OS/KVM 副作用封装.

**非目标** (模型须预留清晰边界, 但本轮不实现具体机制):

- 跨网络 `Precopy` / `Postcopy` 的数据面传输、限流与收敛算法本身 (本轮只确立生命周期中的 `Exporting` 准入、冲突冻结与提交点所有权移交协议);
- Guest Agent / `virtio-vsock` 业务层协作关机协议 (仅建模宿主注入触发器如 ACPI 电源键的 "等待 guest" 语义);
- `aarch64` 架构特化的电源/时钟细节与机密计算生命周期.

## 2. 研究问题

每个问题均须落到可检验的结论 (决定 + 理由 + 内核/源码依据), 并注明对 `api`、`vmm` 及设备/内存子系统的影响.

### Q1 状态空间、构建阶段与外部 API 契约对齐

- 当前张力:
  - `docs/lifecycle.md` 定义顶层 `Vmm = Configuring | Importing | Owned { guest } | Stopping | ErrorHeld` 与内层 `Guest = Running | Paused | Busy`, 刻意不设 `Built` 与正常驻留 `Stopped`;
  - `crates/api/src/lifecycle.rs` 同时提供 `Build` 与 `Start`, `crates/api/src/instance_info.rs` 的 `VmState` 则定义为 `Configuring | Built | Running | Pausing | Paused | Stopping | Stopped`.
- 需要回答:
  - "已构建 VM 但尚未运行首条 guest 指令" 与 "从快照冷恢复完成待唤醒" 在领域模型中是否统一表示为 `Vmm::Owned { guest: Guest::Paused }` (配合必要的纯数据元数据), 还是需要独立状态? 控制面是否同时保留 `Build` 与 `Start`?
  - 内部嵌套状态 (含 `Busy` 子类、活跃的 `Exporting` 或 `GracefulShutdown` 倒计时、`ErrorHeld`) 如何无歧义地投影到外部 `GetInstanceInfo` 的 `VmState`? `VmState::Stopped` 应移除还是仅用于退出报告?
  - 全量操作准入表 `(State, Operation) -> Admit | Reject` 如何表达为单一纯函数, 避免分散在各 handler 中的 `if state == ...` 检查?
- 当前取向 (2026-12-09): 先以 `docs/lifecycle.md` 为基线 (不设 `Built` 与正常驻留 `Stopped`), `crates/api` 的对外状态与操作集视 M0 对照调研结果确定最终形态.

### Q2 慢路径退出、`immediate_exit` 与两阶段静止 (`Quiesce`) 协议

- 当前张力: `docs/drafts/snapshot.md` §2 假设 vCPU 完成在途 `VcpuSlowExit` 后, "必须再次进入 `KVM_RUN` (带 `immediate_exit = 1`) 收到 `-EINTR` 以收敛 `complete_userspace_io`", 该假设尚未经内核源码逐行核对与 `/dev/kvm` 实测.
- 需要核实与回答:
  - Linux `arch/x86/kvm/x86.c` 中 `kvm_arch_vcpu_ioctl_run` 处理 `complete_userspace_io` 与检查 `kvm_run->immediate_exit` 的精确先后顺序是什么?
  - 当慢路径退出属于多段拆分 I/O (如 `REP INS/OUTS`、跨页或非对齐拆分 MMIO, 即 `complete_userspace_io` 一次调用后仍需继续退回用户态才能走完单条指令)、或 vCPU 正阻塞于内核态 LAPIC `HLT` (`kvm_vcpu_halt`)、或存在待注入异常/中断 (`KVM_GET_VCPU_EVENTS`) 时, `immediate_exit = 1` + `SIGRTMIN` kick 与 `KVM_GET_REGS` / `KVM_GET_MP_STATE` 的精确交互是什么?
  - 单线程 `vmm-main` 在 `Guest::Busy(Pausing)` 期间必须同时满足: (1) 继续消费并应答在途 `VcpuSlowExit`, (2) 等待所有设备 Worker 排空在途 `io_uring` / 阻塞 I/O 并交回 `Core` (含已在途的 `DeviceLifecycle::Resetting`), (3) 等待或回滚所有在途 `memory` retire 以满足 `crates/memory` 的 `pending_retires == 0` 快照前置条件, (4) 停靠 `chardev` 宿主输入. 各通道与等待方向的拓扑如何设计才能从构造上根除死锁?
  - Worker 在 `Paused` 期间应采用 "线程保持存活并停靠、按值归还 `Core`" 还是 "退出线程、`Resume` 时重新 spawn"? 二者与线程级 seccomp、启动延迟及 `Handover` 的取舍是什么?

### Q3 时间、时钟与内核态中断/定时器在暂停、恢复与快照间的连续性

- 暂停 (`Running -> Paused -> Running`) 与快照恢复 (`Paused -> Snapshot -> Restore -> Running`) 横跨多个内核态计时器与中断源:
  - `kvmclock` (`KVM_GET_CLOCK` / `KVM_SET_CLOCK`、`KVM_CLOCK_TSC_STABLE`、`KVM_CLOCK_REALTIME` 标志) 与防 guest soft-lockup 的 `KVM_KVMCLOCK_CTRL`;
  - 每 vCPU 的 `TSC`、`TSC_DEADLINE` MSR 与内核态 LAPIC timer;
  - 内核态 `PIT2` (`KVM_CREATE_PIT2`)、IOAPIC / 8259A PIC 边沿与电平状态 (`KVM_GET_IRQCHIP` / `KVM_SET_IRQCHIP`).
- 需要核实与回答:
  - 四大参考 VMM 与 Linux KVM 如何冻结并补偿暂停期间流逝的宿主机物理时间, 防止恢复瞬间定时器风暴、时钟跳变或中断丢失?
  - 内核态 `PIT2` 在暂停与快照捕获下是否存在 one-shot 完成态歧义或 IRQ 竞态, 是否需要特定捕获顺序或用户态辅助?
  - `FrozenKvmState` 的提取时机: 是每次进入 `Paused` 都在 Stage 2 全量提取 VM 与每核状态 (使 `PausedGuest` 直接持有完整可序列化纯数据, `export_snapshot(&PausedGuest)` 零 ioctl 且幂等), 还是 `Paused` 仅冻结执行与时钟、导出/移交时按需提取? 各 `KVM_GET_*` ioctl 是否有隐式修改内核态的副作用?

### Q4 四类操作的并发交互、抢占合流 (`Confluence`) 与超时策略

- 对照 `docs/lifecycle.md` §3 的四类运行期操作 (整机互斥级、领域级、等待 guest、可中止导出):
  - **领域级 vs 整机互斥级**: 当 `memory` retire (等待 QSBR 宽限期与租约归零) 或设备异步复位正在进行时收到 `Pause` / `ResetVm`, 是等待其自然收敛还是主动触发 `Fact::Abort` 回滚以缩短暂停延迟?
  - **`Busy` -> `Stopping` 抢占合流**: 当 `Guest::Busy(Pausing | Resetting)` 尚未收敛时收到 `PowerOffVm`、`ShutdownVmm`、guest 致命退出或宿主超时, 已停靠与未停靠的执行体如何无死锁地直接合流进 `Vmm::Stopping`? 被打断的挂起请求收到何种标准错误?
  - **单调升级策略 `ShutdownWithStrategy`**: Stage 1 (`Owned::Running` 等待 guest 优雅关机倒计时) 与单独发来的 `Pause`、`ResetVm`、`PowerOffVm`、`ShutdownVmm` 或 guest 提前触发 `S5` 关机交错时的状态演进与定时器清理规则是什么?

### Q5 `Owner` 析构分级、`Stopping` 收敛、`ExitFacts` 与 `ErrorHeld` / `Handover` 边界

- 离开 `Vmm::Owned` 存在三条资源语义完全互斥的出口:
  1. **本机停机 (`Stopping`)**: 踢停 vCPU -> 停设备 Worker -> **刷盘 (`flush`/`fsync`) 与有序断连** -> join 全部线程 (`AllExited`) -> 释放 KVM 与设备 -> **最后**释放 `HostMemory` -> 记录 `ExitFacts` 并退出进程.
  2. **所有权移交 (`Handover` / `Precopy` 提交点之后)**: 按值消耗 `Owned` -> **仅关闭本进程持有的本地 fd 副本, 严禁刷盘、重置设备、打洞或 unlink 共享 socket/文件** -> 退出空壳进程.
  3. **故障现场保留 (`ErrorHeld`)**: 开启 `error_hold` 且命中不可恢复故障时 -> 仅踢停冻结 vCPU -> **完整保留 `HostMemory` 映射、`KvmVm`、`KvmVcpu` 与日志现场**供外部 GDB/dump 排障 -> 仅响应只读状态查询与 `ShutdownVmm`.
- 需要回答:
  - 如何制定并强制 `Owner` 类型的析构铁律 (例如: `Drop` 绝不刷盘、绝不重置共享硬件态、绝不 unlink 外部可见路径、绝不无限阻塞; 有副作用的收尾必须经按值消耗的显式方法分流)?
  - **悬挂线程与 `HostMemory` 安全**: 若某 vCPU 或 Worker 线程因内核/存储故障卡死而触发 `StoppingTimeout` (未能拿到 `AllExited` 证明), 直接 `JoinHandle::join()` 会永久挂死, 而直接 `Drop` `HostMemory` (`munmap`) 又会在卡死线程仍持 HVA 时破坏 `crates/memory` 的 VA 生命周期契约. 如何通过 `AllExited` 证明门控 `HostMemory` 释放 (无证明时故意放弃 `munmap`, 交由进程退出由内核原子回收地址空间)?
  - `ExitFacts` 并半格的具体分类 (`HostStopTrigger`、`GuestExitEvent`、`FaultFact`)、`should_error_hold(&facts, &policy)` 与 `derive_exit_code(&facts)` 的精确规则是什么?

### Q6 硬复位 (`ResetVm` 与 Guest 触发重启) 的边界与资源复用

- Guest 内部重启触发源 (`KVM_SYSTEM_EVENT_RESET`、ACPI `RESET_REG`、`0xcf9`、i8042 `0xfe`、triple fault) 与控制面 `ResetVm`:
  - 默认策略是 "退出 VMM (交由上层编排重建, 如 Firecracker)" 还是 "原地硬复位重启 (如 QEMU / Cloud Hypervisor)", 抑或作为 `VmSpec` 的显式策略枚举 (`RebootPolicy::Exit | Reset`)?
  - 若执行原地硬复位 (`Guest::Busy(Resetting)`): 哪些 `Owner` 原地复用 (`KvmVm`、`HostMemory` 预留与 `SealedMemfd`、宿主 `chardev` 连接与磁盘 fd), 哪些状态必须排空并重置 (Worker 归还 `Core`、清空动态 MSI-X / GSI / `ioeventfd` 投影、重装内核/PVH 引导信息与初始寄存器)? 与 Virtio 1.4 中 "`virtio-mem` 设备复位不得改变已插块与内容" 的规则如何区分 (设备级 reset vs 系统级 reset)?

### Q7 构建与冷恢复流水线 (`Configuring -> Owned` 与 `Importing -> Owned`) 及失败隔离

- 结合 `docs/kvm-boot-ordering.md` (Linux 6.18+ SRCU 延迟规避) 与 `crates/memory::validate_restore` (`ValidatedRestore` 证明):
  - 冷启动构建与快照/热升级导入的精确分阶段偏序如何用 typestate 固定 (`纯校验签发证明 -> HostMemory 就绪 -> KvmVm<NoIrqchip> 关 quirk 并集中注册初始 memslot -> 内核/内存加载 -> create_irqchip -> create_vcpu 与 CPUID/寄存器/时钟/IRQChip 严格依赖序 -> 绑定宿主端点 -> Owned::Paused`)?
  - API 交互配置模式下若 `Build` / `Start` 半途失败 (如内核镜像损坏或磁盘打开失败), 如何保证已创建的局部 `Owner` 干净释放并退回 `Configuring` (允许管控修正配置重试或发 `ShutdownVmm`), 而不污染进程状态?

### Q8 进程外壳、信号、Seccomp 与事件循环拓扑 (`main` / `api-server` / `vmm-main`)

- 审查现有主线外壳代码 (`src/main.rs`、`src/init.rs`、`src/api_server/`、`crates/vmm/src/vmm_server.rs`) 需解决的问题:
  - **多次信号语义**: `src/init.rs:120` 目前仅 `select!` 接收一次 `SIGINT`/`SIGTERM` 后即退出信号任务. 当进程处于 `GracefulShutdown` 等待期或 `ErrorHeld` 冻结态时, 连续信号的幂等或升级语义如何设计? `SIGPIPE`、`SIGHUP`、`SIGXFSZ`、`SIGXCPU` 如何处理?
  - **控制面退出收尾握手**: `src/main.rs:62-72` 在 `vmm-main` 线程返回后立即调用 `api_server.graceful_shutdown()`. 当客户端通过 UDS 请求 `POST /v1/shutdown-vmm` 或 `POST /v1/live-upgrade/handover-state` (响应体携带 `SCM_RIGHTS` 移交 fd) 触发 `vmm-main` 退出时, 如何保证 `hyper-uds` 已将完整 HTTP 响应与 fd 刷入内核 socket 缓冲后再关闭服务与退出进程, 且 `RemoveApiSockGuard` 在热升级共享/移交场景下不误删新实例接管的路径?
  - **单线程事件循环与非取消保证**: `vmm-main` 运行在单线程上下文 (`#[tokio::main(flavor = "local")]`). 依据 `AGENTS.md` ("不把 async 当成不阻塞或可安全取消的保证"), 如何组织 `vmm-main` 主循环使其只在顶层多路复用等待事件, 状态转移本身同步原子完成, 且各通道 (`VmmRequest`、`VcpuSlowExit`、`WorkerEvent`) 具备明确容量边界与无死锁背压?
  - **线程角色与 Seccomp 安装时机**: `vmm-main`、`vcpu`、`device-worker`、`api-server` 四类线程各自何时安装 BPF filter (在 `KickSignal` / 线程本地绑定 / `io_uring` 初始化之后、进入不可信负载之前)?

### Q9 形式化切分

- 将整个生命周期子系统切分为三层:
  - **纯决策层**: 顶层与内层状态机准入/转移表、抢占合流规则、`ShutdownStrategy` 升级状态机、`ExitFacts` 并半格与终结分流 (`should_error_hold` / `derive_exit_code`)、`VmSpec` 静态校验.
  - **并发与移交协议层**: 跨线程静止与停机收敛协议 (`vmm-main` + vCPU + Worker + 内存 retire)、跨进程 `Handover` / `Precopy` 提交点所有权移交协议.
  - **外壳副作用层**: `Vmm` / `Guest` / `Owner` / `Proof` typestate 承载、vCPU 线程循环与 `VcpuKicker` 配合、`vmm-main` 事件驱动外壳、信号与 UDS 收尾握手.
- 为每一层确定验证手段 (纯决策层 `proptest` + 未来 Rust 形式化工具; 协议层 TLA+ / TLC; 外壳层 `lifelab` KVM/多进程实测).

## 3. 待检验的不变量 (初稿)

- **L1 单一所有权与静默移交**: 任意时刻同一 VM 的可变后端资源 (`VmFd`、可写存储后端、宿主字符端点、共享 `memfd`) 至多由一个进程的 `Vmm::Owned` 驱动; 越过移交提交点后, 源进程在类型上失去对已移交后端执行刷盘、设备复位、打洞或路径删除的能力.
- **L2 静止完整性 (`AllParked`)**: 进入 `Guest::Paused` 时, 必无任何 vCPU 处于或即将进入 `KVM_RUN`, 无未完成的 `complete_userspace_io` 或在途 `VcpuSlowExit`, 无活跃设备 Worker 或在途异步 I/O, 且在途内存 retire 数为 0 (`pending_retires == 0`).
- **L3 停顿无死锁与关机单调抢占**: 任意慢路径退出、异步设备复位、内存 retire 与控制面请求交错下, `Pause` / `ResetVm` 不会形成环路等待; `ShutdownVmm` 在全部状态 (`Configuring`、`Importing`、`Owned` 各子态、`ErrorHeld`) 均能单调抢占并在有界时间内抵达终结 (或超时记入 `StoppingTimeout`).
- **L4 析构序与悬挂线程内存安全**: 只有在取得 `AllExited` 证明 (全部 vCPU 与 Worker 线程已 join, KVM 与 I/O 引擎已释放) 后才允许释放 `HostMemory` 执行 `munmap`; 若触发 `StoppingTimeout` 未能收齐线程, 外壳严禁在进程退出前 `munmap` `HostMemory`.
- **L5 退出事实确定性**: `ExitFacts::merge` 构成有限并半格 (交换律、结合律、幂等律); 同一组触发器、guest 事件与故障无论按何种并发时序汇入, 最终 `ExitFacts`、`ErrorHeld` 判定与进程退出码唯一确定.
- **L6 请求必有应答**: 每个进入 `vmm-main` 的 `VmmRequest` 在一切非 panic 路径上 (含状态拒绝、`Busy` 被关机打断、构建失败回滚、正常关机与 `Handover` 返回) 必须且只能回复一次, 且 UDS 层在进程退出前完成该响应 (及附带 fd) 的发送.
- **L7 局部故障隔离**: `Configuring` 阶段的配置/构建失败、运行期的非法请求或可回滚的领域级变更失败, 仅拒绝该请求并回滚局部副作用, 不终止或损坏既有状态.
- **L8 时间与中断连续性**: 跨 `Pause -> Resume` 与 `Snapshot -> Restore -> Resume`, guest 单调时钟不倒退、不因暂停时长产生突发跳变或 soft-lockup, 中断芯片与定时器不丢中断、不伪造重复中断.

## 4. 初始假设 (待证实或推翻, 不是结论)

- **H1**: 将 "已构建未启动" 与 "快照冷恢复完成" 统一表示为 `Vmm::Owned { guest: Guest::Paused }` (辅以纯数据布尔/枚举标记是否已运行过), 可以消除独立的 `Built` 状态与翻倍的转移分支, 同时兼容 `Build` + `Start` 与一步式 `Start`.
- **H2**: `vmm-main` 采用单线程事件驱动循环, 只在顶层 `select!` 等待外部/内部通道与定时器事件, 把每次事件响应写成纯同步决策 `step(state, event) -> (state, Vec<Command>)` 加非跨状态 `.await` 的命令分发, 能从根源上消除 Rust async 任务取消造成的状态撕裂.
- **H3**: 强制所有 `Owner` 遵守 "`Drop` 只做无外部语义的本地句柄释放或非阻塞停机通知, 绝不刷盘、重置共享设备或 unlink 路径", 并将本机停机与热升级移交拆成按值消耗 `Owner` 的两个互斥消费方法, 可从构造上杜绝移交后误刷盘与误删文件.
- **H4**: Linux x86 KVM 在慢路径退出后可通过明确的 `immediate_exit` + `KVM_RUN` (`-EINTR`) 或内核文档化接口在有界步数内彻底完成当前指令的 `complete_userspace_io`, 且 Worker 停靠时按值归还 `Core`, 从而使 `PausedGuest` 成为纯只读可导出的确定性状态. (须由 L1 探针在 `/dev/kvm` 上实测验证多段 MMIO / `REP` PIO 边界!)
- **H5**: 用线性不可丢弃的 `ReplyToken` 封装 `VmmRequest` 应答通道 (未显式回复在 debug 下触发断言, 析构兜底返回明确中断错误), 并在进程外壳层等待 UDS 连接刷空触发退出的那条响应后再退出, 可严格保证 L6.

## 5. 对照调研

产出 `docs/drafts/lifecycle-survey.md` 及分对象子报告 `docs/drafts/lifecycle-survey/*.md`: 按 Q1-Q8 整理对照表, 并重点记录各实现的**已知死锁、竞态、状态撕裂与维护痛点** (附精确源码行号).

| 对象 | 重点位置 (`.references/` 下) | 主要对应问题 |
| :--- | :--- | :--- |
| QEMU | `qemu/system/runstate.c`, `qemu/system/runstate-action.c` (`RunState` 转移表与 panic/reset/shutdown 策略), `qemu/system/cpus.c` (`pause_all_vcpus`, `cpu_stop_current`, BQL 与 kick 死锁预防), `qemu/system/cpu-timers.c` (虚拟时钟冻结/恢复), `qemu/system/vl.c`, `qemu/system/async-teardown.c`, `qemu/accel/kvm/kvm-all.c`, `qemu/target/i386/kvm/kvm.c`, `qemu/migration/migration.c` (precopy/handover 提交点与回滚) | Q1, Q2, Q3, Q4, Q5, Q6 |
| Cloud Hypervisor | `cloud-hypervisor/vmm/src/lib.rs` (主事件循环与信号), `cloud-hypervisor/vmm/src/vm.rs` (`VmState`、`pause`/`resume`/`power_button`/`reset`/`shutdown` 与设备树停启顺序), `cloud-hypervisor/vmm/src/cpu.rs` (`VcpuManager` kick/pause 同步与已知 Barrier 死锁模式), `cloud-hypervisor/vmm/src/device_manager.rs`, `cloud-hypervisor/vmm/src/api/mod.rs`, `cloud-hypervisor/vmm/src/migration/mod.rs`, `cloud-hypervisor/vmm/src/seccomp_filters.rs` | Q1, Q2, Q3, Q4, Q6, Q7, Q8 |
| Firecracker | `firecracker/src/vmm/src/lib.rs` (`Vmm` 主结构与退出路径), `firecracker/src/vmm/src/builder.rs` (冷启动与快照恢复构建顺序), `firecracker/src/vmm/src/rpc_interface.rs` (`Preboot` vs `Runtime` 状态隔离与请求准入), `firecracker/src/vmm/src/vstate/vm.rs`, `firecracker/src/vmm/src/vstate/vcpu.rs` (vCPU 状态机: `Paused`/`Running`/`Exited` 与信号 pause 握手), `firecracker/src/vmm/src/persist.rs` (冻结提取顺序与时钟处理), `firecracker/src/vmm/src/signal_handler.rs` | Q1, Q2, Q3, Q5, Q7, Q8 |
| crosvm | `crosvm/src/crosvm/sys/linux.rs` (主控制循环、`VmRunMode`、关机与复位汇聚), `crosvm/src/crosvm/sys/linux/vcpu.rs` (`VcpuRunMode`、`immediate_exit` 与慢路径退出协同), `crosvm/vm_control/src/lib.rs` (`VmRequest` / Tube 控制协议与挂起/恢复), `crosvm/devices/src/bus.rs` (设备 sleep/wake/snapshot 生命周期), `crosvm/swap/src/lib.rs` | Q2, Q3, Q4, Q5, Q6, Q8 |
| Linux KVM | `linux/Documentation/virt/kvm/api.rst` (`KVM_RUN`, `immediate_exit`, `KVM_EXIT_SYSTEM_EVENT`, `KVM_GET_CLOCK`/`KVM_SET_CLOCK`, `KVM_KVMCLOCK_CTRL`, `KVM_GET_VCPU_EVENTS`), `linux/Documentation/virt/kvm/vcpu-requests.rst`, `linux/virt/kvm/kvm_main.c`, `linux/arch/x86/kvm/x86.c` (`vcpu_run`, `complete_userspace_io`, 寄存器与事件顺序), `linux/arch/x86/kvm/lapic.c`, `linux/arch/x86/kvm/i8254.c` | Q2, Q3, Q6, Q7 |
| 本项目现状 | `docs/lifecycle.md`, `docs/kvm-boot-ordering.md`, `docs/drafts/{threading,snapshot,virtio,console}.md`, `src/{main,init}.rs`, `src/api_server/`, `crates/api/src/{lib,lifecycle,instance_info,live_upgrade}.rs`, `crates/vmm/src/{lib,vmm_server,kvm}` | Q1 - Q9 全面对齐 |

## 6. 试验台

位置: `crates/vmm` 内的 `#[cfg(test)] mod lifelab` (可按需提取与 `memlab` 共用的最小 32 位保护模式 guest 辅助, 保持在 `#[cfg(test)]` 内, 不引入完整设备模型). 被验证的生命周期纯决策层与 typestate 放在 `crates/vmm` 正式模块中, 试验台负责用真实 `/dev/kvm`、多线程、信号与 UDS 探测内核事实并施加并发压力.

| 场景 | 内容 | 对应 |
| :--- | :--- | :--- |
| L1 | **`complete_userspace_io` 与 `immediate_exit` 精确语义探针**: guest 执行单次 PIO、字符串批量 PIO (`REP OUTS` / `REP INS`)、普通 MMIO、跨页/拆字多段 MMIO 以及内核态 LAPIC `HLT`; 在退回用户态处理慢路径期间置 `immediate_exit = 1` 并发 kick, 对比直接 `KVM_GET_REGS` / `KVM_GET_VCPU_EVENTS` 与再次 `KVM_RUN` (`-EINTR`) 下的 `RIP`、目标寄存器、剩余计数及重入恢复正确性 | Q2, H4, L2 |
| L2 | **暂停/恢复与冷恢复的时钟及定时器连续性**: guest 配置 `kvmclock`、LAPIC timer / `TSC_DEADLINE` 与 `PIT2` (periodic 及 one-shot), 在暂停数百毫秒后原地 `Resume` 以及导出状态重建新 `KvmVm` 冷恢复, 实测不同 `KVM_SET_CLOCK` 标志、捕获/恢复顺序下的单调性与待注入 IRQ 一致性 | Q3, Q7, L8 |
| L3 | **多 vCPU 慢路径 + 模拟异步 Worker/复位 + `Pause`/`Resume`/`Shutdown` 并发压力**: 多 vCPU 紧密触发慢路径请求 `vmm-main`, Worker 模拟在途 I/O、异步 `Resetting` 与 `memory` retire, 控制面高频随机注入 `Pause`、`Resume` 与 `ShutdownVmm`, 验证零死锁、零慢路径丢失及关机有界抢占 | Q2, Q4, L2, L3 |
| L4 | **`StoppingTimeout`、悬挂线程与 `ErrorHeld` 现场安全**: 注入不可中断阻塞的模拟 Worker 与运行期致命故障, 验证 `Stopping` 超时记入 `StoppingTimeout` 且不卡死在 `join`、未获 `AllExited` 时绝不 `munmap` `HostMemory`, 以及 `error_hold` 开启时冻结现场仍可安全查询并在 `ShutdownVmm` 下退出 | Q5, L4, L5 |
| L5 | **`Handover` 跨套接字 fd 移交与零误刷验证**: 源实例静止在 `Paused` 后按值拆出 `SealedMemfd` 与模拟后端 fd (带写入计数/哨兵的临时文件与 socket), 经 `hyper-uds` `SCM_RIGHTS` 移交目标实例并销毁源实例; 验证源端析构零额外刷盘/零 unlink, 目标端恢复运行后内存与 I/O 连续完好 | Q5, Q7, H3, L1 |
| L6 | **`ResetVm` 原地硬复位探针**: 在保持同一 `KvmVm` 与 `HostMemory` 预留存活的前提下, 对已写脏内存并绑定动态路由的运行中 guest 执行 `ResetVm`, 验证 Worker 排空、路由清理与重引导的隔离性 | Q6 |
| L7 | **进程外壳信号与 UDS 退出收尾握手**: 测试 `POST /v1/shutdown-vmm`、`HandoverState` 与连续多次 `SIGINT`/`SIGTERM` 并发到达时, 客户端 100% 收到完整 HTTP 应答与移交 fd、`ExitFacts` 汇聚确定且无残留僵尸任务 | Q8, H5, L5, L6 |

机器始终具备 `/dev/kvm`, 每个场景写成可确定性断言的自动化测试.

## 7. 形式化产物

- **纯决策层 (`crates/vmm/src/decision/`)**:
  - 保持纯函数、不可变值与简单枚举/集合结构, 零 I/O、零锁、零时间系统调用 (超时作为外部输入 `Fact::Timeout` 喂入).
  - 用 `proptest` 覆盖: `ExitFacts` 并半格代数性质 (L5)、请求准入表完整性、任意随机事件序列下的状态机合法性与 `ShutdownVmm` 单调吸收性 (L3)、`ShutdownStrategy` 升级路径确定性.
- **并发与移交协议 (`docs/specs/lifecycle/`)**: 用 TLA+ 编写规约, 并用 TLC 在有限模型规模下做穷尽状态与活性检查, **规约先于生产外壳代码落地**:
  1. **静止、抢占与停机收敛协议 (`QuiesceAndStop.tla`)**: 建模单线程 `vmm-main`、`N` 个 vCPU (含 `KVM_RUN`、`complete_userspace_io` 收敛步、慢路径通道往返、guest 主动退出/故障)、设备 Worker (`Inactive` / `Running` / `Resetting`) 与内存 `Retiring` 计数, 在并发 `Pause`、`Resume`、`ResetVm`、`ShutdownVmm` 与超时下的安全性 (`L2`、`L3`、`L4`、`L6`) 与公平性假设下的活性.
  2. **跨进程状态移交提交协议 (`HandoverCommit.tla`)**: 建模源 VMM (`Owned -> Exporting -> HandedOver`)、目标 VMM (`Importing -> Owned`)、传输通道与共享后端资源 (`memfd`、存储后端), 验证任意故障/中断/关机交错下单一写者不变量 (`L1`: 永不双写、源端提交后零刷盘/零重置) 与提交点前无损回滚性质.

## 8. 里程碑与决策门

| 里程碑 | 产出 | 决策门 |
| :--- | :--- | :--- |
| **M0 对照调研** | `docs/drafts/lifecycle-survey.md` 与 `docs/drafts/lifecycle-survey/{qemu,cloud-hypervisor,firecracker,crosvm,linux-kvm}.md` | 评审 Q1-Q8 调研结论, 拍板 `Built`/`Stopped` API 取舍 (Q1)、复位默认策略 (Q6) 与 `Paused` Worker/KVM 冻结粒度 (Q2/Q3) |
| **M1/M2 探针与模型精化** | `crates/vmm` 内 `lifelab` 探针 (优先 L1、L2、L4、L5), 实测记录 `docs/drafts/lifecycle-findings.md`, 修订 `docs/lifecycle.md` (或阶段草案 `docs/drafts/lifecycle-model.md`) | 实测确认 `complete_userspace_io` 收敛步 (L1)、暂停时钟补偿方案 (L2) 与 `Owner` 无副作用 `Drop` 规范 (Q5) |
| **M3 形式化规约与纯层** | `docs/specs/lifecycle/{QuiesceAndStop,HandoverCommit}.tla` (+ TLC 配置与检查记录); `crates/vmm/src/decision/` 纯状态机、`ExitFacts` 与 `proptest` | TLC 全配置零错误通过; 纯决策层性质测试全绿 |
| **M4 外壳收敛与主线合入** | 必要时修订 `crates/api` (`VmState` 与生命周期操作) 与 `docs/crates.md`; 落地 `crates/vmm/src/{state,vcpu}`、`vmm_main` 事件循环与根包信号/UDS 收尾握手 | 全量工作区测试与 `lifelab` L1-L7 通过, `vmm_main` 脱离 `todo!()` 进入可运行闭环 |

## 9. 风险与控制

- **把生命周期做成包揽一切设备的巨型状态机**: 对策: 顶层生命周期只管理进程所有权维度 (`Vmm`)、整机执行态维度 (`Guest`)、准入/抢占与收敛证明 (`AllParked` / `AllExited`); 具体领域协议 (`memory` retire、`virtio` 传输复位、PCI BAR 路由) 保持在各自模块内, 仅以窄信号/计数向生命周期层汇报 "可静止 / 已静止".
- **未经实测盲信 KVM 边界行为**: 对策: `complete_userspace_io`、`immediate_exit`、内核态 LAPIC `HLT` 与 `PIT2` / `kvmclock` 暂停行为一律先过 L1/L2 探针与内核源码核对, 不凭经验猜测.
- **Rust `Drop` 隐式副作用破坏热升级与悬挂线程安全**: 对策: 在 M1 明确列出所有 `Owner` 清单及其析构分类表, 用线性消费方法 + 编译期证明令牌 (`AllExited`、`HandoverCommitted`) 替代 `Drop` 中的刷盘、unlink 与无条件 `munmap`.
- **试验台膨胀为平行 VMM**: 对策: `lifelab` 仅驻留 `#[cfg(test)]`, 只为探测内核事实与压测生命周期外壳服务, 纯决策与正式 `state` / `vcpu` 模块一旦就位即直接在测试中驱动正式模块 (同 `memlab` S2 驱动 `crates/memory`).

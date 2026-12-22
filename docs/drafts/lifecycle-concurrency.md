# VMM 生命周期并发协议草案

> 状态: 并发协议草案 (2026-12-14). 输入: `docs/lifecycle.md`, `docs/drafts/lifecycle-survey.md`, `docs/drafts/memory.md`, `crates/memory`, `crates/vmm/src/kvm`.

本文档只覆盖运行期各执行体之间的并发协议、内存耦合边界、核心不变量清单以及下一步 TLA+ 规约 (`QuiesceAndStop.tla`) 的建模范围. 截至 2026-12-14, D1、D2、D3(a)、D4 (细化)、D5、D6 与 `Pausing` 超时/中止规则已决, 内存侧规则 (M-a/M-b/M-c 与 fixed buffer 投影) 已定, D3(b)(c) 采用暂行方案 (时钟专题研究进行中, 见 `docs/drafts/clock-survey.md`).

---

## 1. 执行体与所有权

**决定**: 采用 "单线程独占控制面 + 独立 vCPU 线程 + 常驻设备 Worker" 拓扑 (`docs/drafts/threading.md` §2 与 `docs/drafts/lifecycle-survey.md` Q2/Q8). 理由是彻底消除 `Arc<Mutex<dyn BusDevice>>` 带来的锁序反转与所有权倒置, 让所有跨切面状态转移都在单线程同步完成.

### 1.1 线程角色与持有物

| 线程角色 | 数量 | 核心职责 | 持有的 Owner 与能力值 | QSBR 角色 |
| :--- | :--- | :--- | :--- | :--- |
| `api-server` | Tokio 异步任务集 (独立于 `vmm-main`) | 监听 UDS、编解码 HTTP 请求、向 `vmm-main` 提交 `VmmRequest` 并刷空响应 | `VmmClient`、UDS 监听器与连接句柄 | 不注册 |
| 信号转发任务 | 1 | 持续消费 `SIGINT`、`SIGTERM`、`SIGHUP`, 转发为控制面停机事件 | `VmmClient` (或专用高优先级信号发送端) | 不注册 |
| `vmm-main` | 1 (单线程事件循环) | 独占 `Machine` 状态树、消费慢路径退出、协调 `Pausing`/`Resume`/`Stopping`、驱动 `crates/memory` retire 与 `ViewCell` 发布 | `Machine`、`KvmVm`、`HostMemory`、全部 `VcpuKicker`、各 vCPU 的 `RunTarget` 槽句柄、全部设备非活跃态 `Core` (停靠期)、`Arc<QsbrDomain>`、自身的 `QsbrReader` (默认 offline) | 仅在需要访问 guest 内存时注册并短暂 online (见 §5 决定 M-b) |
| `vcpu-N` | N (每核 1 线程) | 执行 `KVM_RUN` 紧循环, 将慢路径 I/O 与 guest 系统事件转发给 `vmm-main`, 按 `RunTarget` 停靠或退出 | `!Send` `BoundVcpu` (`crates/vmm/src/kvm/kick.rs:76-81`)、对应的 `RunTarget` 读端、慢路径发送端 + 专属应答通道 | 基线不注册 (见 §5 决定 M-a) |
| `worker-M` | M (按设备或队列组常驻, D2) | 驱动独立 `io_uring` 与 `KVM_IOEVENTFD` / `KVM_IRQFD` 快路径, 经 `ViewGuard` / `GuestReadLease` / `GuestWriteLease` 访问 guest RAM | 独立 `io_uring` 实例、运行期按值借入的设备 `Core` (含 `Arc<ViewCell>`、irqfd、后端 Owner)、独占的 `QsbrReader` (`crates/memory/src/qsbr.rs:230`) | 注册; 阻塞等待 `epoll`/`io_uring` 或停靠期间必须 `offline()` |

### 1.2 通道与同步原语拓扑

| 路径 | 机制 | 容量 / 形态 | 发送方是否可能阻塞 | 依据与说明 |
| :--- | :--- | :--- | :--- | :--- |
| `api-server` -> `vmm-main` | 有界 MPSC (`VmmRequest`, 携带线性 `ReplyToken`) | 有界 (与 `hyper-uds` `max_connections` 对齐) | 否 (满载时 API 层立即回 `503`, 替代当前 `crates/vmm/src/vmm_server.rs:13` 的无界通道) | `docs/drafts/lifecycle-survey.md` Q8 |
| 信号转发 -> `vmm-main` | 独立控制通道或 watch/原子合并槽 | 有界且不可被普通 API 请求挤占 | 否 (信号事件做集合/计数合并) | 保证 `ShutdownVmm` 单调抢占不被满载 API 队列阻塞 |
| `vcpu-N` -> `vmm-main` | 慢路径与事件通道 (`VcpuSlowExit` / `VcpuReport`) | 有界, 容量 `>= max_vcpus` (按需预留停靠回执余量) | 永不阻塞: 每核至多 1 条在途慢路径请求, 未收到应答前不会发送下一条 | 构造上消除通道反向背压死锁 |
| `vmm-main` -> `vcpu-N` (应答) | 每核专属单槽应答 (oneshot 或 per-vCPU condvar 槽) | 1 | 永不阻塞 | 仅在对应 vCPU 处于 `SlowExitPending` 时写入 |
| `vmm-main` -> `vcpu-N` (控制) | 电平触发 per-vCPU `RunTarget` 槽 + `VcpuKicker::kick()` | 单槽状态 (`Run` / `Park { epoch }` / `Exit`) | 永不阻塞 | 见 §2 决定 |
| `vmm-main` -> `worker-M` (控制) | 电平触发目标槽 (`Active { epoch }` / `Park { epoch }` / `Exit`) + 唤醒 `eventfd` + 一次性 `Activate { epoch, core }` 消息 | 单槽目标 + 按值传递 `Core` | 永不阻塞 | D2, 见 §3.3 |
| `worker-M` -> `vmm-main` (事件) | 有界 MPSC (`WorkerEvent`, 含 `Parked { epoch, core }`、设备领域事件、故障上报) | 按设备数与队列上界静态配额 | 永不阻塞 (每轮停靠每 Worker 至多 1 条 `Parked` 回执) | 归还 `Core` 按值交回唯一所有权 |

### 1.3 等待图无环论证

系统无死锁的核心不在于事后检测, 而在于让跨线程阻塞等待图从构造上成为有向无环图 (DAG):

1. **所有阻塞等待边仅指向两类节点**:
   - **指向 `vmm-main`**: `vcpu-N` 等待慢路径应答或等待 `RunTarget` 解除 `Park`; `worker-M` 在停靠态阻塞在控制 `eventfd` 上等待重新借入 `Core` 或退出指令 (同时可被投影撤销命令唤醒并处理, 见 §3.2); `api-server` 连接协程等待 `ReplyToken` 回复.
   - **指向内核 / 外部 I/O**: `vcpu-N` 阻塞在 `KVM_RUN` (随时可被 `VcpuKicker::kick()` 以 `SIGRTMIN` 打断返回 `-EINTR`); `worker-M` 阻塞在 `io_uring_enter` / `epoll_wait` (随时可被控制 `eventfd` 唤醒, 且不持有 `OnlineReader` 临界区).
2. **`vmm-main` 的出度为零 (无阻塞等待出边)**:
   - `vmm-main` 只在顶层 `select!` 中同时监听全部事件源 (`VmmRequest`、信号、`VcpuSlowExit`/`VcpuReport`、`WorkerEvent`、定时器).
   - 任意事件处理函数都同步执行: 纯状态推进, 加非阻塞写槽/发信号/发 `eventfd`, 以及只依赖宿主内核就能完成的操作 (如建机). 后者会推迟其它事件, 但不产生等待边. 会等待外部进程的写 (stdout, stderr) 交给专用线程, `vmm-main` 只向不阻塞的队列投递. 函数栈内严禁 `JoinHandle::join()`、严禁 `Barrier::wait()`、严禁同步 `recv()` 等待某个特定 vCPU 或 Worker.
   - 主循环结束后的收尾 (等控制台与日志写完) 可以等待, 但必须有时限.
   - 因此等待图上不存在任何从 `vmm-main` 出发指向其它执行体或外部进程的阻塞边, 也不存在 `vcpu-N` 与 `worker-M` 之间的互相等待边, 环路在拓扑上不可构造.
3. **对照参考实现反例 (`docs/drafts/lifecycle-survey.md` §3.1)**:
   - **反例 B3 (Cloud Hypervisor)**: vCPU 写 `DRIVER_OK` 在设备内阻塞于 `Barrier::new(2)` 等待 Worker 激活, 而主线程 `CpuManager::pause()` 在函数栈内阻塞等待全部 vCPU 停靠, 形成 `vmm-main -> vcpu -> worker` 环路并触发 1s 超时与状态撕裂 (`pci_device.rs:1333-1344`, `cpu.rs:2784-2788`). 我们的模型中 `DRIVER_OK` 经慢路径交给 `vmm-main` 同步记录并立即应答 vCPU, 零 `Barrier`.
   - **反例 B4 (Cloud Hypervisor)**: vCPU 写 ACPI/i8042 关机或复位端口时在设备锁内死循环 `while !vcpus_kill_signalled`, 遇到 `pause` 永远不放锁 (`devices/src/acpi.rs:89-110`). 我们的模型中关机/复位端口只作为普通慢路径上报事实并立刻应答 vCPU, 由 `vmm-main` 统一推进停机与发 kick.
   - **反例 B5 (Cloud Hypervisor)**: vCPU 收到 kick 后仅调用单次 `KVM_RUN` 收敛并假定返回 `Ignore`, 遇到跨页多段 MMIO 遗留半条指令或退出循环导致主线程永久等待 (`cpu.rs:1399-1405`). 我们的模型中 `vmm-main` 在 `Pausing` 期间继续服务慢路径, 配合 vCPU 的 `while` 收敛循环直至 `-EINTR`.

---

## 2. vCPU 运行与停靠协议

### 2.1 `RunTarget` 电平触发槽

**决定**: `vmm-main` 向每个 vCPU 线程下发控制意图采用**电平触发的每核 `RunTarget` 共享槽** (`Mutex<RunTarget>` + `Condvar`, 或原子状态 + futex), 而不使用边沿触发的命令消息队列.

```rust
enum RunTarget {
    /// Enter or continue KVM_RUN.
    Run,
    /// Converge any in-progress userspace I/O to EINTR, report Parked(epoch), and sleep.
    Park { epoch: u64 },
    /// Absorbing terminal target: converge or exit immediately without re-entering guest.
    Exit,
}
```

- **理由**:
  1. **状态幂等、不丢不重**: `vmm-main` 只需更新槽值并调用 `VcpuKicker::kick()` (以及在 vCPU 可能处于 `Parked` 睡眠时 `notify_one()`), 永不阻塞, 无需考虑命令队列容量上限或重复 `Pause` / 抢占 `Exit` 导致的命令积压与乱序.
  2. **`epoch` 区分停靠代次**: 每次 `Pausing` 递增 `epoch`, 可消除上一轮 `Pause`/`Resume` 延迟到达的旧回执误匹配当前轮次.
  3. **`Exit` 为单调吸收态**: 一旦写入 `RunTarget::Exit`, 任何路径不得再将其改回 `Run` 或 `Park`, 天然满足 `Busy -> Stopping` 合流单调性, 且极易在 TLA+ 中建模.
- **依据**: `crates/vmm/src/kvm/kick.rs:1-14` (`VcpuKicker::kick` 协议说明) 与 `crates/vmm/src/kvm/vcpu.rs:77-89` (`KvmVcpu::run` 仅在 `EINTR` 时清零 `immediate_exit`).

### 2.2 vCPU 线程状态机与单循环收敛

每个 vCPU 线程抽象为以下 6 个局部状态 (其中 `Converging` 为建模与观察状态, 代码中不设独立分支):

| vCPU 状态 | 含义 |
| :--- | :--- |
| `InGuest` | 位于 `KVM_RUN` 内 (含执行 guest 指令与内核态 `HLT` 阻塞) |
| `SlowExitPending` | `KVM_RUN` 返回 `IoIn`/`IoOut`/`MmioRead`/`MmioWrite`, 已将 `VcpuSlowExit` 发给 `vmm-main` 并等待单槽应答 |
| `Converging` (建模/观察状态) | `immediate_exit = 1` 且当前指令剩余拆分 I/O 分段 `> 0`; 代码中没有对应的独立分支, 由普通运行循环自动完成收敛直至 `VcpuExit::Interrupted` (`-EINTR`) |
| `Parked` | 已在 `Interrupted` 后读到 `RunTarget::Park { epoch }`, 向 `vmm-main` 上报 `Parked { epoch }` 并阻塞等待 `RunTarget` 变为 `Run`、`Park { epoch' > epoch }` 或 `Exit`. 醒来后直接按新目标处理: 看到更新的 `Park { epoch' }` 时再次上报并停靠, 不进入 `KVM_RUN` |
| `Held` | 已把 guest 主动退出或致命退出上报给 `vmm-main`, 只等待 `Exit` (`RunTargetReader::wait_for_exit`). 在 `Pausing` 中它不会停靠, 但该上报必然抢占进入 `Stopping`. 将来实现 `error_hold` 时还须响应 `Park` |
| `Exited` | 在 `Interrupted` 后读到 `RunTarget::Exit` (或遇到不可恢复 `KvmError` 上报故障后), 退出线程循环并析构 `!Send` `BoundVcpu` |

**收敛循环规则**:

1. **只在 `Interrupted` 时读取 `RunTarget` (单循环自动收敛)**:
   - `vmm-main` 总是先写入 `RunTarget` 槽再调用 `VcpuKicker::kick()`; 信号处理器将 `immediate_exit` 置 `1`, 而 `KvmVcpu::run()` 只在收到 `EINTR` 时将其清零 (`crates/vmm/src/kvm/vcpu.rs:77-88`).
   - 因此 vCPU 线程无需在慢路径应答后额外检查 `RunTarget` 或手动置 `immediate_exit = 1`, 也就从构造上消除了 "忘记置 1" 的错误分支. 正常运行与停靠收尾共用同一个循环:

```rust
loop {
    match bound.run()? {
        exit @ (IoIn { .. } | IoOut { .. } | MmioRead { .. } | MmioWrite { .. }) => {
            forward_and_wait_reply(exit); // same path whether running or converging
        }
        Interrupted => match run_target.read() {
            RunTarget::Run => continue,
            RunTarget::Park { epoch } => park_until_changed(epoch),
            RunTarget::Exit => break,
        },
        other => report_guest_event(other), // S5 / reset / fault as facts
    }
}
```

   - 慢路径收到应答后直接进入下一轮 `bound.run()`, 由内核执行 `complete_userspace_io`: 若期间已有 kick 到达且还有剩余分段, 内核跳过 `wants_to_run` 检查继续抛出下一段慢路径; 直到末段收尾完成才返回 `-EINTR` (`VcpuExit::Interrupted`), 此时清零 `immediate_exit` 并读取 `RunTarget` 决定继续运行、停靠或退出.
   - **有限步终止**: 单条 x86 指令的拆分 I/O 分段数有固定上界 (`KVM_MAX_MMIO_FRAGMENTS == 2`, 每段按 8 字节切片), 且每轮重入至少推进一段, 故一旦 `immediate_exit = 1` 必然在有限步内抵达 `Interrupted` (对应 C3).
2. **仅在 `EINTR` 清零 `immediate_exit` 的无丢唤醒论证**:
   - 依据 `crates/vmm/src/kvm/kick.rs:4-14` 与 `crates/vmm/src/kvm/vcpu.rs:77-88`, 信号处理函数 `handle_kick` 仅写 `immediate_exit = 1`, 而 `KvmVcpu::run()` 只在收到 `EINTR` 后才写 `immediate_exit = 0` (正常退出绝不清零).
   - 情况 A (kick 到达于 `KVM_RUN` 内): 内核立刻打断 guest 或 `vcpu_block` 返回 `EINTR`, `run()` 清零并返回 `Interrupted`, vCPU 在 `Interrupted` 分支读取最新 `RunTarget`.
   - 情况 B (kick 到达于用户态处理慢路径期间): 信号处理器置 `immediate_exit = 1`; vCPU 收到慢路径应答后直接重入 `KVM_RUN`, 内核在执行完 `complete_userspace_io` (及所有剩余分片) 后返回 `EINTR`, vCPU 在 `Interrupted` 分支读取最新 `RunTarget`, 不会丢失唤醒.
   - 情况 C (kick 到达于 `run()` 清零 `immediate_exit` 之后、vCPU 在 `Interrupted` 分支读取 `RunTarget` 之前): vCPU 读到最新 `RunTarget` 立即处理, `immediate_exit` 上残留的 `1` 最多只会在未来某次恢复 `Run` 时引发一次多余的 `Interrupted` (重读 `RunTarget == Run` 后无害重入), 绝不会丢失唤醒.
3. **Guest 主动退出与致命退出**:
   - `Shutdown` (triple fault)、`SystemEvent` (ACPI S5 / 复位 / 崩溃)、`FailEntry`、`InternalError`、`Unhandled` 以及 `KvmError` 一律作为纯事件上报 `vmm-main`, vCPU 线程本身不执行任何全局停机或跨核操作; 上报后 vCPU 暂停在 `RunTarget` 等待 `vmm-main` 统一下发 `Exit` (或 `Park` 供 `error_hold` 保留现场).

### 2.3 `/dev/kvm` 实测内核事实 (Linux `7.0.0-44-generic`)

探针位于 `crates/vmm/src/kvm/convergence_tests.rs`, 在真实 `/dev/kvm` (带内核 irqchip, 16 位实模式单页 RAM `0x1000..0x2000`) 连续运行 3 轮全绿, 实测记录如下:

| 探针用例 | Guest 指令与激励 | 实测退出序列与寄存器结果 | 锁定的协议结论 |
| :--- | :--- | :--- | :--- |
| `cross_page_mmio_write_needs_second_run_before_eintr` | `mov eax, 0x11223344; mov [0x2ffe], eax; inc cx; jmp $` (跨 `0x3000` 页边界), 第 1 段后置 `immediate_exit=1` | `MmioWrite(0x2ffe, len=2)` -> `MmioWrite(0x3000, len=2)` -> `Interrupted`; 拼接数据 `44 33 22 11`; `rip=0x100a` (恰在 `inc cx`), `rcx=0` | `complete_emulated_mmio` 返回 `0` 时内核跳过 `wants_to_run` 检查直接抛出第 2 段; 必须 `while` 循环收敛至 `Interrupted`, 单次重入不足以完成跨页写 |
| `cross_page_mmio_read_completes_before_eintr` | `mov eax, [0x2ffe]; inc cx; jmp $`, 填入 `[0x78, 0x56, 0x34, 0x12]`, 第 1 段后置 `immediate_exit=1` | `MmioRead(0x2ffe, len=2)` -> `MmioRead(0x3000, len=2)` -> `Interrupted`; `rax=0x12345678`, `rip=0x1004`, `rcx=0` | 跨页 MMIO 读同样在 `Interrupted` 前抛出全部 2 段并完成目标寄存器写回, 且不执行下一条指令 |
| `single_mmio_write_then_eintr` | `mov eax, 0x11223344; mov [0x3000], eax; inc cx; jmp $`, 第 1 次后置 `immediate_exit=1` | `MmioWrite(0x3000, len=4)` -> `Interrupted`; `rip=0x100a`, `rcx=0` | 单页 MMIO 写仅需 1 次重入即返回 `Interrupted` |
| `pio_in_completes_before_eintr` | `mov dx, 0x3f8; in al, dx; jmp $`, 填入 `0x5a` 后置 `immediate_exit=1` | `IoIn(0x3f8, len=1)` -> `Interrupted`; `rax=0x5a`, `rip=0x1004` | 单次 PIO 读经重入完成 `AL` 写回并在 `Interrupted` 停在下一条指令 |
| `rep_insb_into_ram_stops_at_iteration_boundary` | `rep insb` (`ES:DI=0x1800, CX=8, DX=0x3f8`) 接 `out 0x3f9, al`, 首 exit 后置 `immediate_exit=1` | `IoIn(0x3f8, len=8)` -> `Interrupted` (`extra_exits=0`); RAM `0x1800..0x1808` 写入全部 8 字节, `completed=8, cx=0, rdi=0x1808, rip=0x1000`; 随后恢复 `run()` 直接落到 `IoOut(0x3f9)` 无重复 `IoIn` | KVM 批量提交 8 字节并在耗尽读缓冲时跳过 `RIP` 写回 (`linux/arch/x86/kvm/emulate.c:5216-5234,5542-5558`), 停在 `cx=0, rip=0x1000` 的合法架构边界 (x86 上 `CX=0` 的 `rep insb` 为空操作, 恢复即推进无重复 I/O) |
| `kick_during_in_kernel_hlt_returns_eintr` | `hlt; jmp $`, 跨线程 `VcpuKicker::kick()` 连续 2 轮 | Round 1 与 Round 2 均返回 `Interrupted`, 两轮均保持 `mp_state=3 (KVM_MP_STATE_HALTED)`, `rip=0x1001` | 信号可随时打断内核态 `vcpu_block` 返回 `EINTR` 且不篡改 `HALTED` 状态, 重复重入与 kick 均不卡死 |

- **对已有草案的修正注记**: `docs/drafts/snapshot.md:24` 原称 "必须再次进入 `KVM_RUN` (带 `immediate_exit = 1`) 收到 `-EINTR`" 的单次表述对跨页多段 MMIO 不成立 (上述前两条探针已实证第 1 次重入收到第 2 段 `MmioWrite`/`MmioRead` 而非 `Interrupted`). 本文档已将其修正为 `while` 收敛循环 (`snapshot.md` 原文暂不修改, 列入 §9).

---

## 3. Worker 停靠协议

**决定 (D2, 2026-12-14)**: 设备 Worker 采用 **"线程与 `io_uring` 跨 `Pause`/`Resume` 常驻停靠, `Core` 作为对 guest 与后端的全部权限包随运行借出、停靠时按值收回 `vmm-main`, 仅在 `Stopping`/`Handover` 退出线程"** 的模式.

- **理由**:
  1. 让 "`Paused` 期间无设备在活动" 成为编译期所有权事实而非标志位约定, 快照导出零锁、零竞态;
  2. 避免 `Resume` 重建线程与 `io_uring` 的延迟, 且 `vmm-main` 进入 `Owned` 安装窄 seccomp 后无需保留 `clone` / `io_uring_setup` 权限 (`docs/drafts/lifecycle-survey.md` Q2/Q8).
- **依据**: `docs/drafts/lifecycle-survey.md` Q2 (crosvm `BlockAsync` 正例与 Firecracker `pause_vm` 不停 Worker 的反例 B7)、`crates/memory/src/lease.rs:254-285`、`crates/memory/src/qsbr.rs:243-310`.

### 3.1 核心原则: `Core` 是权限包

凡是能让 Worker 影响 guest 或外部后端的状态与句柄, 全部收拢进 `Core`; Worker 线程只保留宿主执行资源:

| 归属 | 内容 | 理由 |
| :--- | :--- | :--- |
| 随 `Core` 借还 | virtqueue 状态 (desc/avail/used 地址、`next_avail`/`next_used` 游标、event idx) 与设备运行期纯数据状态 | 快照所需的纯数据; 停靠后由 `vmm-main` 独占只读导出 |
| 随 `Core` 借还 | guest 内存访问能力 (`Arc<ViewCell>` 或包装它的能力值) | 停靠的 Worker 手上只剩 `QsbrReader` 而没有 `ViewCell`, 在类型上无法读/写 guest 内存 |
| 随 `Core` 借还 | 中断注入端 (`KVM_IRQFD` 绑定的 `EventFd`) | 停靠的 Worker 在类型上无法注入中断, 从所有权上保障设备侧满足 Stage 2 "不再有新中断源" 前提 |
| 随 `Core` 借还 | 后端 Owner (磁盘 fd、tap fd 等) | `Paused` 时 `vmm-main` 直接持有全部后端 fd, 为 Handover 经 `SCM_RIGHTS` 移交做准备 |
| 随 `Core` 借还 | `io_uring` fixed buffer 槽位句柄 (若启用) | 提交 fixed-buffer 请求必须持有该句柄, 停靠的 Worker 没有 `Core` 就无法通过已注册缓冲区访问 guest 内存, 在 API 层面保持 "`Core` 是权限包" 的原则 |
| 留在 Worker 线程 (常驻) | 线程本身、`io_uring` 实例、`QsbrReader` (`!Send`, 绑定线程)、控制通道与唤醒 `eventfd` | 均属宿主执行资源, 不属于快照, 也不构成对 guest 或后端的权限 |

- **fixed buffer 作为投影 (内存侧决定, 2026-12-14 修订)**:
  - **定位**: guest 内存可以注册为 `io_uring` fixed buffer. 它本质上是一种长期 pin 投影, 与 KVM memslot、VFIO DMA 映射、vhost-user 区域同类, 必须纳入统一 retire 协议, 在提交点之前撤销.
  - **撤销操作**: 由拥有该 ring 的 Worker 执行 `IORING_REGISTER_BUFFERS_UPDATE` 清空对应槽位, 或整体注销已注册缓冲.
  - **完成信号**: 更新/注销调用返回, 并且引用旧槽位的在途请求都已返回 CQE. 走 fixed buffer 的请求仍须持有目标块租约 (标脏与 retire 屏障均依赖租约), 因此后半句已由 "宽限期后目标租约归零" 覆盖.
  - **不撤销就打洞的后果**: `PUNCH_HOLE` 会将页从 memfd 移除, 但被内核 pin 住的旧页不会消失; 之后 guest 重新访问拿到新页, 而 `io_uring` 仍在读写旧页, 数据静默分叉 (与 VFIO pin 的 F8 隐患同类). `balloon` 丢弃落在已注册区段内的页时, 同样必须先撤销对应投影.
  - **暂停与移交**: `Paused` 不需要撤销 fixed buffer (pin 不影响快照导出); Handover 提交后旧进程退出、ring 随进程销毁, 目标端按需重新注册即可.
  - **基线策略**: 基线不启用 fixed buffer, 作为后续性能优化 (与 "热路径先保证正确性, 优化后置" 一致); 启用前需先经 `memlab` 实测 (见 §9.3).

### 3.2 Worker 局部状态

| Worker 状态 | 持有物 | QSBR 状态 |
| :--- | :--- | :--- |
| `Idle` (初始化后 / `Paused` 期间) | `io_uring`、`QsbrReader` (不含 `Core`) | `offline` |
| `Active` (正常处理队列) | `io_uring`、按值借入的 `Core` (含内存能力、irqfd、后端 Owner)、`QsbrReader` (仅在短临界区内短暂切为 `OnlineReader`) | 等待 `io_uring`/`epoll` 时 `offline`; 处理队列头/申请租约时短暂 `online`, 边界 `quiescent()` 或 `offline()` |
| `Draining` (收到 `Park` 或 `Exit` 通知) | `io_uring`、`Core`、尚未收齐的在途 I/O 租约 | 等待 CQE 时 `offline` |
| `Exited` | 无 | 已 drop `QsbrReader` (释放读者槽位) |

- **`Idle` 状态的 Worker 必须继续响应投影撤销命令** (例如 `RevokeFixedBuffers { ranges }`): 撤销仅是对宿主 `io_uring` 实例的控制操作, 不需要 `Core`, 也不访问 guest 内存. 若 `Idle` Worker 不响应撤销, `Pausing` 期间需要撤销 fixed buffer 的在途 retire 会形成 `vmm-main` 等 retire 归零 -> retire 等 Worker 撤销 -> Worker 等 `Activate` 的死锁环路 (见 §6 C12).

### 3.3 控制与停靠顺序

- **控制原语**: 与 vCPU 的 `RunTarget` 同构, 每个 Worker 拥有一个电平触发的目标槽 (`Active { epoch }` / `Park { epoch }` / `Exit`) 并配唤醒 `eventfd`; `Core` 本身通过一次性消息按值传递:
  - `vmm-main` -> Worker: `Activate { epoch, core }`;
  - Worker -> `vmm-main`: `Parked { epoch, core }`.
- **停靠严格偏序** (收到 `Park { epoch }` 与 `eventfd` 唤醒后):
  1. **停止取新描述符**: 不再从 virtqueue avail 环弹新描述符, 不再申请新 `GuestReadLease` / `GuestWriteLease`.
  2. **排空在途 I/O**: 按 §3.4 分类分别等待 CQE 完成或取消并回退游标.
  3. **写租约标脏、释租约与中断收尾**: 对每笔完成的写请求严格按 **内核写完 -> 按实际写入字节标脏 (`finish` / `finish_dirty_all` / `abort_untouched`) -> 释放租约 token** (`crates/memory/src/lease.rs:254-285`) 处理, 随后写 used 环并正常向 `irqfd` 注入中断. 此时允许发中断是安全的: Stage 2 仅在全部 Worker 停靠之后才开始, 这些中断会被完整冻结进 LAPIC/IRQChip 状态, 不会造成撕裂.
  4. **归还 `Core` 并保持 `offline()`**: 在确认在途请求数为 0 且不持有 `OnlineReader` 后, 发送 `Parked { epoch, core }`, Worker 切回 `Idle` 状态并保持 `QsbrReader` (`offline()`) 阻塞等待控制 `eventfd`.
- **恢复扫描**: Worker 收到 `Activate { epoch, core }` 后, **先完整扫描一遍全部已激活队列**, 再进入 `io_uring`/`epoll` 事件等待. 这等价于重敲一遍 `queue_evt` (无需额外写 eventfd), 且天然覆盖 §4.1 第 4 条中在 `Pausing` 期间被延迟的队列通知副作用.

### 3.4 两类在途 I/O 的排空方式

| I/O 类别 | 典型场景 | 排空策略与租约/游标规则 |
| :--- | :--- | :--- |
| 有界完成 | 块设备读写、`fsync` | 必须等待 CQE 完成; 文件 I/O 下发块层后基本不可取消, 内核可能仍在向 guest 缓冲做 DMA, 租约必须持有到对应 CQE 返回 |
| 等待事件 | tap 收包、console 输入、vsock 收包 | 提交 `IORING_OP_ASYNC_CANCEL` 取消 (poll 型等待可取消), 租约仍持有到取消对应的 CQE 返回; 已从 avail 环取出但未消费的描述符执行**游标回退** (把 `next_avail` 退回, 参照 QEMU `virtqueue_unpop` / `virtqueue_rewind`) |

- **游标回退合法性与必要性**: `next_avail` 是设备私有内部游标, guest 只能观测 used 环; 未写入 used 环的描述符在 guest 视角下等价于从未取出. 若不单独区分等待事件类 I/O, 一台网络空闲的 VM 会因为等待永远不来的数据包而永久无法暂停.

### 3.5 阻塞操作只放在 Worker 上

- 所有可能阻塞的后端操作 (如块设备 `flush` / `fsync`) **一律由 Worker 通过自己的 `io_uring` 执行** (例如 `IORING_OP_FSYNC`), 严禁由 `vmm-main` 在主循环中同步调用, 以维护 §1.3 "`vmm-main` 永不阻塞" 的等待图无环前提.
- **`Exit` 排空顺序**:
  1. 停止取新描述符;
  2. 按 §3.4 排空全部在途 I/O;
  3. 通过 `io_uring` 提交 `flush`/`fsync` 并等待完成;
  4. 归还 `Core` (或在 `Stopping` 下按 D5 规则就地 drop 本地句柄);
  5. 退出线程并 drop `QsbrReader` 释放读者槽位.
- **Handover 边界**: 提交点之后严禁再执行 flush; 可写后端的 flush 必须在提交点之前、`Exporting` 阶段由 Worker 完成, 与 D5 的 "`Owner::drop` 零刷盘" 铁律一致.

### 3.6 超时

- **`Pausing` 排空超时**: 按 §4.1 的用户决定处理 (仅向调用方报告超时与滞后诊断, VM 继续尝试暂停; 不自动升级为整机故障).
- **`Stopping` 排空 / flush 超时**: 仍由 `StoppingTimeout` 兜底 -- 若某 Worker 因存储或内核 D 态卡死而无法在超时前退出, 无法签发 `AllExited` 证明, 外壳严禁对 `HostMemory` 执行 `munmap` (对应 D5, 见 §4.4).

### 3.7 代价与边界

- **运行期热插设备需要新 Worker**: 因 `vmm-main` 进入 `Owned` 安装窄 seccomp 后不再保留 `clone` / `io_uring_setup`, 未来支持运行期热插设备时, 新建 Worker 线程交给独立的单线程 spawner (`docs/drafts/lifecycle-survey.md` Q8); 基线不包含热插, 暂不需要.
- **多设备共享 Worker**: 设备数量较少时每设备/队列组常驻一个线程与 ring 开销可忽略; 未来设备数量很多时, 可让多个设备共享一个 Worker 线程, 每个设备的 `Core` 仍独立按值借还, 上述协议保持不变.

---

## 4. `Pausing` / `Resume` / `Stopping` 协议

### 4.1 `Guest::Busy(Pausing)` 两阶段静止

**Stage 1 (Quiesce)**:
1. `vmm-main` 递增 `park_epoch`, 将全部 vCPU 的 `RunTarget` 设为 `Park { epoch }` 并逐个调用 `VcpuKicker::kick()`. 若某 vCPU 的 `Started { kicker }` 尚未处理, 此时无法 kick 它; 处理 `Started` 时只要目标不是 `Run` 就必须补 kick, 否则停在内核 (如 `HLT`) 的 vCPU 永远不会停靠.
2. 同时向全部活跃设备 Worker 发送 `Park` 信号并唤醒其控制 `eventfd`, 停靠宿主 `chardev` 输入任务.
3. `vmm-main` 留在顶层 `select!` 循环中, 持续:
   - 消费并应答所有在途与收敛期产生的 `VcpuSlowExit` (满足 §1.3 无环要求);
   - 消费 `WorkerEvent::Parked { epoch, core }` 回收 `Core`;
   - 推进在途内存 retire 状态机 (`crates/memory/src/retire.rs:169`, 包括轮询 `QsbrDomain::poll` 与观察 `observe_leases_drained`, 见 §5 决定 M-c).
4. **`Pausing` 期间慢路径副作用延迟生效**:
   - 在 `Pausing` 开始之后, vCPU 收尾时转发的慢路径如果会触发需要 Worker 参与的副作用 (例如 guest 写 `DRIVER_OK` 激活设备、走非 `ioeventfd` 路径的队列通知), `vmm-main` 照常完成设备寄存器语义并应答 vCPU, 但副作用**只记录为设备纯数据状态, 不借出 `Core`, 也不唤醒 Worker**, 等到 `Resume` 时再生效.
   - `Resume` 时 Worker 拿到 `Core` 会按 §3.3 先完整扫描一遍全部已激活队列, 因此队列通知不会丢失.
   - 理由: 保证任意 Worker 一旦在本轮 `Pausing` 中归还 `Core`, 离开 `Pausing` 之前绝不会被重新激活 (见 §6 C10); 这与 §5.3 决定 M-c 的 "全 Worker 停靠后 retire 集合单调递减" 属于同一类停靠单调性.
5. **Stage 1 完成条件** (三者必须全部满足):
   - 全部 `N` 个 vCPU 已回报 `Parked { epoch }` (说明每个 vCPU 均已收敛至 `-EINTR`, 无在途 `complete_userspace_io` 与 `VcpuSlowExit`);
   - 全部 `M` 个 Worker 已归还 `Core` (说明全部在途 `io_uring` 与租约均已排空并完成标脏);
   - `pending_retires == 0` (全部在途内存 retire 已完成或回滚).
6. **超时与显式中止策略 (决定, 2026-12-14)**:
   - **默认超时 1 分钟, 仅报告不取消**: 在 `Busy(Pausing)` 中收到某个等待者的 `Fact::Timeout` 时, 机器状态与各执行体目标槽均不变 (见 §6 C11), 唯一的动作是用该到期等待者的 `ReplyToken` 回复 `Err(PauseTimedOut { lagging })`, 诊断信息列出滞后的 vCPU、Worker 与 retire. 不提供单次请求的超时覆盖 (调用侧已有 `VmmClient::call_timeout`, 语义与 `crates/vmm/src/vmm_server.rs:64-73` 的 "timeout does not cancel the operation" 完全一致), 暂不提供可替换的超时策略.
   - **多等待者模型**: 外壳持有一组 `(ReplyToken, deadline)` (2026-12-21 修订, 原先放在 `Busy(Pausing)` 中). 等待者不影响状态转移, 该回复什么由转移后的状态决定, 所以外壳在每次转移之后统一答复, 状态本身保持为纯数据. 暂停期间重复收到 `Pause` 时, 挂到同一次暂停上作为新的等待者, 每个等待者各自维护独立的 1 分钟截止时间.
   - **后续观测与代价**: 到期等待者的 token 在超时时刻已被消耗; 待后续 Stage 1 与 Stage 2 真正完成后 VM 进入 `Paused`, 已超时的调用方通过 `GetInstanceInfo` 观察到 `Pausing -> Paused` 的状态迁移. 停滞等待期间, 已停靠的 vCPU 保持冻结, guest 处于停顿状态.
   - **离开 `Busy(Pausing)` 的出口与全部剩余等待者的回复**:
     - (a) 收敛完成进入 `Paused`: 全部剩余等待者回复 `Ok(())`;
     - (b) 抢占合流进入 `Stopping` (`ShutdownVmm` / 信号 / guest 退出, D4 决定): 全部剩余等待者回复 `Err(InterruptedByShutdown)`;
     - (c) `Resume` 显式中止 (决定): 全部剩余等待者回复 `Err(PauseAborted)`.
   - **`Resume` 显式中止语义**: Stage 1 完全可逆, 中止等价于从部分停靠状态执行恢复路径. 已停靠的 Worker 收到 `Activate { epoch, core }` 并扫描全部已激活队列; 仍在 `Draining` 的 Worker 目标槽改回 `Active`, 排空后继续工作 (不进入 `Idle`); 全部 vCPU 的 `RunTarget` 改为 `Run` 并唤醒; §4.1 第 4 条中被延迟的慢路径副作用照常生效; `Resume` 自身的 `ReplyToken` 在恢复动作下发完成后回复 `Ok(())`, 机器状态直接从 `Busy(Pausing)` 回到 `Running` (见 §6 C14).

**Stage 2 (时间锚点与停表)**:
- **必做部分 (决定, D3(b)(c) 暂行方案)**: 各 vCPU 在停靠时于本地线程采集 TSC 并随 `Parked { epoch }` 上报 (不在 Stage 2 请求 vCPU 采集, 否则 `vmm-main` 会等待 vCPU, 违反 C1); Stage 1 完成后 `vmm-main` 调用 `KVM_GET_CLOCK`, 二者共同构成时间锚点; 对内核 `PIT2` 写入 `mode = 0xff` 停表; 签发不可伪造的 `AllParked` 证明后迁入 `Guest::Paused`. 用户态时钟修正 (恢复时扣除暂停时长、平移 `KVM_VCPU_TSC_OFFSET`、重设 PIT) 的细节留给 x86 时钟专题 (`docs/drafts/clock-survey.md`).
- **完整状态提取时机 (D3(a) 决定, 2026-12-14)**: 暂停时不立即全量提取所有寄存器与设备状态, 以避免纯 `Pause -> Resume` 场景的冗余开销; 完整 `FrozenKvmState` 延迟到首次快照或移交导出时提取, 通过 typestate `Paused<Live>` -> `Paused<Frozen>` 按值转移并缓存 (`export_snapshot` 与 Handover 仅接受 `&PausedGuest<Frozen>`, 重复导出天然零 ioctl 且字节级幂等; `Resume` 按值消耗 `Paused<*>`, 缓存随之作废, 从类型上杜绝 QEMU `vcpu_dirty` 布尔标志缺陷). **LAPIC 定时器风险**: 停表只覆盖 `PIT2`, 内核 LAPIC 定时器的 `hrtimer` 在暂停期间仍按宿主机物理时间运行, 长时间暂停后可能到期并改写 `IRR`; 延迟提取会拍到到期之后的状态, 在 "冻结虚拟时间" 语义下该到期不应发生, 由时钟专题给出修正方案 (见 `docs/drafts/clock-survey.md`).
- **PIT2 停表注记**: 已决定暂行停表 (`mode = 0xff`) + 用户态修正方案, 暂不启用 `KVM_CAP_SPLIT_IRQCHIP`; 停表本身 (`mode = 0xff` 销毁内核 PIT 定时器并排空 `kvm-pit` 线程, 避免 `Paused` 期间异步注入 IRQ 0 破坏静止前提) 由时钟专题实测确认.

### 4.2 `Paused -> Running` (`Resume`)

- `Resume` 的每一步都不等待其它执行体, 因此是一次原子转移, 没有 `Busy(Resuming)` 状态. 严格按 `Pausing` 的逆序执行:
  1. 按时间锚点执行冻结虚拟时间的用户态修正, 并恢复 PIT (细节见时钟专题), 同时恢复宿主 `chardev` 输入; 若处于 `Paused<Frozen>`, 缓存随 `Resume` 按值消耗 `Paused<*>` 而作废;
  2. 先唤醒全部设备 Worker, 通过 `Activate { epoch, core }` 按值交还 `Core`; Worker 拿到 `Core` 后**先完整扫描一遍全部已激活队列**再进入事件等待 (等价于重敲 `queue_evt`, 防止跨暂停或冷恢复丢通知并覆盖 §4.1 延迟副作用, 参见 §3.3);
  3. 最后将全部 vCPU 的 `RunTarget` 设为 `Run` 并唤醒各 vCPU 线程重新进入 `KVM_RUN`.

### 4.3 `Busy` 期间的请求准入与抢占合流 (D4, 2026-12-14 决定)

**核心原则**: 准入表只管 VM 级请求; 进程级关闭和 guest 事实无法拒绝, 不经准入, 直接抢占合流.

**幂等请求与状态不匹配 (2026-12-19 决定)**: `Paused` 中的 `PauseVm` 与 `Running` 中的 `ResumeVm` 立即回复 `Ok`, 便于调用方重试; 二者在 `Stopping` 中回复 `ShuttingDown`, 在 `Configuring` 中回复 `InvalidState`. 均不改变状态.

- **抢占合流 (`ShutdownVmm` / 信号 / guest 退出)**: 当 `Guest::Busy(Pausing | Resetting)` 尚未收敛时, 若收到 `ShutdownVmm` (含 `SIGINT`/`SIGTERM`/`SIGHUP`)、guest 致命退出 (triple fault、`InternalError`、`FailEntry`、crash/pvpanic)、guest 正常退出 (ACPI S5) 或 guest 复位 (`RebootPolicy::Exit` 策略下), 立即单调抢占并直接合流进入 `Vmm::Stopping`, 不先回滚也不先恢复:
  1. **全部挂起等待者确定性应答**: 全部剩余等待者 (`ReplyToken`) 立即回复 `Err(InterruptedByShutdown)`, 绝不静默丢弃.
  2. **合并退出事实**: 将触发本次抢占的 `HostStopTrigger`、`GuestExitEvent` 或 `FaultFact` 并入 `ExitFacts` 并半格 (`docs/lifecycle.md` §4.2).
  3. **执行体直接合流**:
     - 已处于 `Parked` 的 vCPU 直接将 `RunTarget` 改写为 `Exit` 并唤醒退出, 绝不先恢复 `Run` 再停;
     - 仍在 `InGuest` / `SlowExitPending` / `Converging` 的 vCPU 同样将 `RunTarget` 置为 `Exit` 并再次调用 `VcpuKicker::kick()` (若处于 `SlowExitPending`, `vmm-main` 照常服务并应答该指令的全部分段, 不给特殊应答, 直到 vCPU 在 `EINTR` 读到 `Exit`);
     - 已归还 `Core` 的 Worker 直接发 `Exit` 通知退出线程; 仍在 `Active` / `Draining` 的 Worker 通知 `Exit`, 排空并落盘后退出.
  4. **在途内存 retire**: 进入 `Stopping` 后不再启动新 retire, 已在途的 retire 随写端关闭直接终止或随进程回收.
- **准入拒绝 (`PowerOffVm`)**: `PowerOffVm` 属于有调用方的 VM 级请求, 在 `Busy(*)` 期间经准入表直接拒绝, 通过 `ReplyToken` 回复 `Err(Busy)` (HTTP 409), 机器状态与各执行体目标槽保持不变 (见 §6 C13). 调用方仍有完整退路: 暂停卡住时可先发 `Resume` 中止暂停再发 `PowerOffVm`, 或直接发 `ShutdownVmm`.
- **guest 正常 S5 与 guest 复位 (2026-12-14 决定)**: guest 正常退出 (ACPI S5) 在 `Busy` 期间到达时, 按 guest 致命退出同样处理, 直接抢占合流进入 `Stopping`. 同时基线只落地 `RebootPolicy::Exit` (D6 决定), 因此 guest 发起的复位 (`KVM_SYSTEM_EVENT_RESET`、`0xcf9`、i8042、triple fault) 等同于一次 guest 退出, 同样直接抢占合流进入 `Stopping`.
- **与在途内存 retire 并发 (D4 决定)**: 暂停或复位撞上在途内存 retire 时, 等其自然收敛, 不强行回滚 (呼应 §5.3 决定 M-c).

### 4.4 `Stopping` 收敛、`AllExited` 与 `error_hold` (决定 D5, 2026-12-14)

**决定 (D5, 2026-12-14)**: 确立 "`Owner::drop` 零刷盘、零共享硬件重置、零路径 `unlink`、零无界阻塞" 铁律, 并用 `AllExited` 证明门控 `HostMemory` 释放:

1. **正常收敛路径**:
   - 各活跃 Worker 在退出前通过自己的 `io_uring` 完成在途排空与可写存储后端的 `flush`/`fsync` (见 §3.5, 避免 `vmm-main` 同步阻塞);
   - 全部 vCPU 与 Worker 线程退出后, `vmm-main` 回收全部 `JoinHandle` (由于线程已上报退出信号, `join()` 非阻塞完成), 签发 `AllExited` 证明;
   - 完成剩余无阻塞的有序断连, 严格按析构序先 drop 设备与 `KvmVm` (关闭 `vm_fd` 批量释放内核 EPT 页表), **最后**凭 `AllExited` 释放 `HostMemory` (`munmap`);
   - 将完整 `ExitFacts` 写入日志, 按纯函数 `derive_exit_code(&facts)` 结束 `vmm-main` 并退出进程.
2. **超时路径 (`StoppingTimeout`)**:
   - 若在停机超时预算内仍有 vCPU 或 Worker 线程卡在内核态未能退出, 无法签发 `AllExited`;
   - 向 `ExitFacts` 记入 `FaultFact::StoppingTimeout`, **严禁调用 `HostMemory` 的 `munmap`** (跳过显式释放或 `mem::forget`), 避免仍持有裸 HVA 的悬挂线程发生 UAF / `SIGSEGV`, 随后结束 `vmm-main` 交由 Linux 内核在进程退出时原子回收残留线程与 `mm_struct`.
3. **`error_hold` 路径**:
   - 开启 `error_hold` 策略且命中运行期不可恢复故障 (且无宿主强制停机触发器) 时, 不经过 `Vmm::Stopping`, 仅通过 `RunTarget::Park` + `VcpuKicker::kick()` 冻结 vCPU 与宿主写入, 原地完整保留 `HostMemory`、`KvmVm`、`KvmVcpu` 与 `ExitFacts` 供外部 GDB/dump 排查; 仅响应只读状态查询与 `ShutdownVmm` (收到 `ShutdownVmm` 后再转入 `Stopping`).

---

## 5. 内存耦合 (内存侧决定)

本节记录内存子系统与 VMM 生命周期接口上的三项明确决定, 用于落实 `crates/memory` 已定稿的不变量 (`docs/drafts/memory.md` §6-§8, `crates/memory/src/qsbr.rs`, `crates/memory/src/lease.rs`, `crates/memory/src/validate.rs`).

### 5.1 决定 M-a: 基线中 vCPU 线程不注册为 QSBR 读者

- **决定**: 基线架构下只有设备 Worker (以及在需要访问 guest 内存时的 `vmm-main`) 注册为 `QsbrDomain` 读者; **vCPU 线程不注册为 QSBR 读者**.
- **理由**:
  1. 我们的慢路径设备模拟全部在单线程 `vmm-main` 执行 (`docs/drafts/threading.md` §2.1), vCPU 线程只负责运行 `KVM_RUN` 与转发 `VcpuSlowExit`, **从不解引用任何 guest HVA**, 不消费 `ViewCell` / `ViewSnapshot`.
  2. Guest 内部指令对 guest RAM 的访问完全由 KVM memslot 与 Linux 内核 SRCU 保护, 与用户态 `QsbrDomain` 无关 (`crates/memory/src/retire.rs` 中外部投影撤销 `Projection::KvmMemslot` 独立于 `GraceProgress`).
  3. 解耦之后, QSBR 宽限期的活性只依赖设备 Worker 的停靠纪律和 `vmm-main` 的事件循环纪律, **不再受 vCPU 生命周期、慢路径延迟或 `HLT` 调度影响**, 彻底消除了 "vCPU 停靠前忘记 `offline()` 拖死宽限期" 的整类风险.
- **未来扩展边界**: 若后续出现必须在 vCPU 线程内直接访问 guest HVA 的设备快路径, 再为对应 vCPU 线程注册 `QsbrReader`, 并强制遵守 "进入 `KVM_RUN` 或阻塞等待之前必须 `offline()`" 的纪律.
- **文档同步**:
  - 已同步修正 `docs/drafts/memory.md` 第 195 行 ("QSBR 宽限期 (D1)") 的表述;
  - 已提交博客 `docs/blog/vmm-memory-6-publish-and-reclaim.md:73` 仍保留 "every vCPU thread ... registers as a participant" 的旧说法, 本步不改已提交博客, 列入 §9 后续修订项.

### 5.2 决定 M-b: 任何线程在 `online` 状态下都不得等待或轮询 grace

- **决定**: 持有 `OnlineReader` (`crates/memory/src/qsbr.rs:270`) 的线程严禁等待宽限期结束, 也不得在 `online` 状态且未报过静止点时调用 `QsbrDomain::poll()` 自等 (否则必然自我死锁: 自身停留在旧 epoch 导致 `poll()` 永久返回 `Err(Lagging)` 包含自己).
- **对 `vmm-main` 的具体约束**:
  1. `vmm-main` 既是唯一写者 (`ViewCell::publish`、`QsbrDomain::start_grace` / `poll`), 也可能在慢路径模拟 (如读取 guest 内存中的描述符或配置表) 时访问 guest 内存.
  2. 因此 `vmm-main` 若注册了 `QsbrReader`, 其默认态必须是 **`offline`** (`QsbrReader`). 仅在具体慢路径函数内部通过限定作用域短暂 `let mut online = reader.online(); { let guard = online.view(&cell); ... } reader = online.offline();` 完成访问, **回到顶层 `select!` 之前必须已归还为 `offline`**.
  3. 每次调用 `QsbrDomain::poll(&ticket)` 之前, `vmm-main` 必须处于 `offline` 状态 (或明确刚调用过 `quiescent()` 且 `ticket` 在此之前创建); 用类型上只在 `offline` 态暴露轮询辅助方法或把 `QsbrReader` 留在顶层结构中, 即可在编译期杜绝自锁.

### 5.3 决定 M-c: 停靠之后 retire 集合单调递减

- **决定**: 与 D4 决定一致 (暂停/复位均等待在途 retire 自然收敛), 落实 `crates/memory/src/validate.rs` 中 "`Paused` 状态下不存在在途 `Retiring`" 的快照前置约束, 采用 **"允许停靠前自然发起 -> 全部 Worker 停靠后只减不增 -> `Pausing` 等待自然收敛而非强行回滚"** 的策略:
  1. **全部 Worker 停靠之前**: 仍允许新 retire 开始 (例如某个 `virtio-mem` Worker 在收到 `Park` 之前已从队列弹出 unplug 请求并向 `vmm-main` 发送了事件). 强行拦截只会引入复杂的中间态回滚.
  2. **全部 Worker 停靠并归还 `Core` 之后**: 再无任何设备 Worker 可发起新的 `RetireRequest`, 且 `vmm-main` 在 `Guest::Busy(Pausing)` 准入表中拒绝新的宿主侧热拔/retire 控制面请求 (`docs/lifecycle.md` §2.2). 自此起 `pending_retires` 集合**严格单调递减**.
  3. **自然快速收敛**: 全部 Worker 归还 `Core` 时均已处于 `offline()` 且已释放所有 `GuestReadLease` / `GuestWriteLease`, `vmm-main` 自身也处于 `offline()`, 因此在途 retire 所需的 `QsbrDomain::poll()` 与 `observe_leases_drained(&GracePeriodPassed, ...)` (`crates/memory/src/lease.rs:129`) 会立即满足; 外部投影撤销 (KVM memslot 删除等, 若涉及 `io_uring` fixed buffer 投影则由 `Idle` 的 Worker 响应完成, 见 §3.2) 完成后 `pending_retires` 即刻归零, 满足 Stage 1 完成条件.
  4. **异常收敛滞后**: 若全部 vCPU 与 Worker 均已停靠, 外部投影亦已撤销, 某 retire 仍迟迟无法归零 (宽限期滞后或租约计数非零), 则表明存在**租约泄漏或临界区违约的内部 bug**. 绝不能静默跳过进入 `Paused`, 而是在超时诊断 (`lagging`) 中报告滞后的 retire 并记录内部故障日志; 默认不升级为整机故障, 与 §4.1 的 `Pausing` 超时策略保持一致.

### 5.4 脏页完整性汇合点

- 结合 `crates/memory/src/lease.rs:254-285` 与 §3.3: 所有通过 `GuestWriteLease` 写入 guest RAM 的设备路径都必须在 `Core` 归还前完成 `finish(n)` / `finish_dirty_all()` / `abort_untouched()`, 且写租约内部严格按 **写完 -> 标脏 -> 释 token** 顺序执行 (未显式提交直接 `Drop` 亦保守标脏整段后再释 token).
- 因此只要满足 Stage 1 完成条件 (全核 `Parked` + 全 Worker 归还 `Core` + `pending_retires == 0`), 宿主用户态已提交的全部写操作必已完整反映在 live `DirtyBitmap` 中, 随后 Stage 2 采集 KVM 脏页并与用户态 `DirtyBitmap` 取并集即构成完整脏页集.

---

## 6. 不变量清单

下表在 `docs/drafts/lifecycle-research.md` §3 的 L2、L3、L4、L6 基础上细化, 并补齐并发协议与内存耦合新增不变量:

| 编号 | 不变量名称 | 精确表述 | 对应基础编号 | 主要验证手段 |
| :--- | :--- | :--- | :--- | :--- |
| C1 | 等待图无环 | 任意可达状态下, 执行体间的阻塞等待关系不含环; `vmm-main` 的主循环不等待任何需要其它执行体 (`vcpu-N`、`worker-M`、`api-server`、日志与控制台线程) 或外部进程 (如 stdout 的读者) 推进的操作 | L3 细化 | TLA+ (`QuiesceAndStop.tla` 无死锁检验) + 代码架构约束 |
| C2 | `RunTarget::Exit` 吸收态 | 任意 vCPU 的 `RunTarget` 一旦进入 `Exit`, 永不再转移回 `Run` 或 `Park { .. }` | 新增 | TLA+ 安全性不变量 + Rust 状态机单调方法 |
| C3 | vCPU 收敛循环有限步终止 | 置 `immediate_exit = 1` 后, 由只在 `Interrupted` 读取 `RunTarget` 的单循环自动达成有限步收敛: 完成全部拆分 I/O 分片并抵达 `VcpuExit::Interrupted`, 不遗留半条指令, 且不因信号竞态丢失唤醒 | L2 细化 | 内核事实探针 (`crates/vmm/src/kvm/convergence_tests.rs`) + TLA+ 活性 |
| C4 | `AllParked` 静止完整性 | 进入 `Guest::Paused` 时: (a) 全核处于 `Parked { current_epoch }`, 无在途 `KVM_RUN`、`complete_userspace_io` 或 `VcpuSlowExit`; (b) 全 Worker 处于 `Idle` 且 `Core` 已按值归还 `vmm-main`, 无在途 `io_uring` 与未释租约 (写租约已完成标脏); (c) `pending_retires == 0` | L2 细化 | TLA+ 安全性不变量 + Rust `AllParked` 证明与 `Core` 线性所有权 |
| C5 | 停靠后 retire 单调递减 | 在 `Busy(Pausing)` 内, 一旦全部 Worker 归还 `Core`, 活跃 retire 集合不再新增元素, 严格单调递减直至归零 (或因故障/关机离开 `Pausing`) | 新增 | TLA+ 安全性与动作约束 + 纯决策层 `proptest` |
| C6 | `online` 期间不等待 grace | 任意线程持有 `OnlineReader` 时不阻塞、不调用 `QsbrDomain::poll()` 等待自身所属 epoch 收敛; `vmm-main` 回到顶层 `select!` 时必处于 `offline` | 新增 | Rust typestate (`QsbrReader` vs `OnlineReader`, `!Send + !Sync` `ViewGuard<'r>`) + TLA+ 安全性 |
| C7 | 关机单调抢占与合流 | `ShutdownVmm` (含信号)、guest 致命退出、guest 正常退出 (S5) 与 `RebootPolicy::Exit` 策略下的 guest 复位在任意状态均可单调抢占 `Busy(*)` 进入 `Stopping` (`PowerOffVm` 在 `Busy(*)` 中被拒绝, 见 C13); 已停靠执行体直接切向 `Exit` 而不先恢复; 公平性下 `Stopping` 必在有限步内以 `AllExited` 或 `StoppingTimeout` 终结 | L3 细化 | TLA+ 安全性与活性 + 纯决策层 `proptest` |
| C8 | `AllExited` 门控 `HostMemory` 释放 | 仅当全部 vCPU 与 Worker 线程已退出并回收 (签发 `AllExited`) 且设备与 `KvmVm` 已释放后, 才允许对 `HostMemory` 执行 `munmap`; 触发 `StoppingTimeout` 时严禁 `munmap` | L4 细化 | Rust typestate / 证明令牌 (`AllExited`) + TLA+ 安全性 |
| C9 | 请求必有且仅有一次应答 | 每个进入 `vmm-main` 的 `VmmRequest` (含正常完成、准入拒绝、`Busy` 被关机打断、中止、超时报告、故障中止) 必经 `ReplyToken` 精确回复一次, 绝不漏回或双回; `Busy(Pausing)` 的每个等待者在完成、抢占、中止或自身超时中恰好收到一次回复, 且在超时上界内必然得到应答 | L6 细化 | TLA+ 安全性与活性 (`QuiesceAndStop.tla`) + 线性 `ReplyToken` 类型 + 单元测试 |
| C10 | 停靠后 Worker 不被重新激活 | 在 `Busy(Pausing)` 内, 某个 Worker 一旦归还 `Core`, 在离开 `Pausing` 之前 `core_owner` 保持为 `VmmMain`; 期间慢路径产生的设备副作用只以纯数据形式挂起待 `Resume` 生效 | 新增 | TLA+ 安全性不变量 |
| C11 | `Pausing` 超时不改变状态 | 在 `Busy(Pausing)` 中收到 `Fact::Timeout`, 只回复该到期的等待者, 机器状态与各执行体的目标槽均保持不变 | 新增 | TLA+ 安全性不变量; 代码中由结构保证: 等待者的超时不进入决策层 |
| C12 | 停靠的 Worker 仍响应投影撤销 | Worker 处于 `Idle` 时, 收到投影撤销命令 (如 `RevokeFixedBuffers`) 后最终完成撤销并回报 `vmm-main`, 避免与在途 retire 死锁 | 新增 | TLA+ 活性 (弱公平) + 负例配置 |
| C13 | 被拒绝的请求不改变状态 | `Busy(*)` 中的 `PowerOffVm` (以及其他被准入表拒绝的请求) 只产生一次拒绝回复, 机器状态与各执行体目标槽均保持不变 | 新增 | TLA+ 安全性不变量 + 纯决策层 `proptest` |
| C14 | `Resume` 中止的完整性 | 从 `Busy(Pausing)` 经 `Resume` 显式中止回到 `Running` 后, 全部 vCPU 目标槽为 `Run`, 已停靠 Worker 的 `Core` 均已借出 (仍在排空的 Worker 目标槽为 `Active`), 被延迟的副作用全部生效 | 新增 | TLA+ 安全性不变量 |

---

## 7. 第 2 步规约范围 (`QuiesceAndStop.tla`)

下一步在 `docs/specs/lifecycle/QuiesceAndStop.tla` 编写 TLA+ 并发协议规约并用 TLC 做穷尽模型检验 (方法论对齐 `docs/specs/q5/Q5Retire.tla`).

### 7.1 建模参与方与状态变量

- **`vmm-main`**: 顶层/内层状态 (`Running` / `Busy(Pausing)` / `Paused` / `Stopping` / `Exited` / `ErrorHeld`), 当前 `park_epoch`, `Pausing` 等待者集合 (上限 `MaxWaiters = 2`, 每个等待者含独立超时状态与 `ReplyToken` 应答计数), 延迟副作用标记, `ExitFacts` 集合, `host_memory_unmapped` 布尔标志.
- **`N` 个 vCPU** (`1..N`): 局部状态 (`InGuest` / `SlowExitPending` / `Parked` / `Exited`, 其中 `Converging` 表示 `immediate_exit = 1 /\ frags > 0` 的观察条件), 对应 `RunTarget` 槽 (`Run` / `Park(epoch)` / `Exit`), `immediate_exit` 标志 (0/1), 剩余 I/O 分片计数 (`0..MaxFrags`, 如 `0..2`), 已回报的 `parked_epoch`.
- **`M` 个 Worker** (`1..M`): 局部状态 (`Idle` / `Active` / `Draining` / `Exited`), `core_owner` (`VmmMain` vs `Worker(m)`), `in_flight_io` 布尔/计数, `qsbr_online` 标志.
- **内存 retire 抽象**: 活跃 `retires` 集合 (容量上限 `MaxRetires`), 每个 retire 的进度 (`Active` -> `GraceDone` -> `LeasesDrained` -> `Done`) 及可选的 `needs_worker_revoke` 标志 (`ProjectionsRevoked` 须等待对应 Worker 回报撤销完成), 与 Worker `qsbr_online` / `in_flight_io` 直接耦合 (无需重复 `Q5Retire.tla` 的逐字节位图细节, 但保留 "所有读者 offline 才可 `GraceDone`, `GraceDone` 后且 `in_flight_io == 0` 才可 `LeasesDrained`" 的关键屏障关系).
- **环境**: 非确定性地注入 `Pause`、`Resume`、`PowerOff`、`ShutdownVmm` 控制面请求, 触发 guest 退出 (致命退出、S5、Exit 策略下的复位), 或触发单个等待者的 `Pausing` 超时与 `Stopping` 超时.

### 7.2 动作集、性质与模型规模

- **主要动作**:
  - 外部激励: `ReqPause` (在 `Running` 发起 `Pausing`; 在 `Pausing` 挂为新等待者, 上限 `MaxWaiters`)、`ReqResume` (在 `Paused` 恢复; 在 `Pausing` 执行显式中止回到 `Running`)、`ReqPowerOff` (在 `Running`/`Paused` 进入 `Stopping`; 在 `Busy` 直接拒绝不改状态)、`ReqShutdownVmm` (全状态单调抢占合流)、`GuestExit` (覆盖致命退出、ACPI S5 与 `RebootPolicy::Exit` 策略下的复位, 在 `Busy` 中统一抢占合流)、`WaiterTimeout(w)`、`StoppingTimeout`.
  - vCPU 动作 (单循环语义, 不建模显式置 `immediate_exit = 1` 分支): 发起多段慢路径退出、收到 `vmm-main` 应答后直接重入 `KVM_RUN` (`frags > 0` 继续抛慢路径, `frags == 0` 且 `immediate_exit = 1` 返回 `EINTR` 清标志)、异步信号投递置 `immediate_exit = 1`、**只在 `EINTR` 时读取 `RunTarget`** 决定继续 `Run` / 进入 `Parked` / 进入 `Exited`.
  - Worker 动作: 借入 `Core` 启动、在 `online` 下发起 I/O 租约或向 `vmm-main` 提议新 retire、排空 I/O 并归还 `Core` 切回 `Idle` (offline) (或观测目标改回 `Active` 后继续工作)、在 `Idle` 或 `Active` 状态下响应投影撤销命令并回报、响应 `Exit` 退出.
  - `vmm-main` 动作: 消费慢路径并应答 (`Pausing` 期间若慢路径触发设备激活/通知副作用则只挂起纯数据状态, 不借出 `Core`)、回收 `Parked` 回执与 `Core`、推进 retire (`GraceDone` -> `LeasesDrained` -> `Done`)、在 `Pausing` 中响应 `WaiterTimeout(w)` 仅回复该到期等待者而不改状态与目标槽、满足 Stage 1 后执行原子 Stage 2 进入 `Paused` 并回复全部剩余等待者 `Ok`、响应 `ReqResume` 中止 `Pausing` 回到 `Running` 并回复全部剩余等待者 `PauseAborted`、响应 `ReqPowerOff` 在 `Busy` 中直接拒绝、合流抢占进入 `Stopping` 并回复全部剩余等待者 `InterruptedByShutdown`、收齐线程签发 `AllExited` 并释放 `HostMemory` (或 `StoppingTimeout` 跳过释放直接 `Exited`).
- **待检验性质**:
  - **安全性 (Invariants)**: C1 (无死锁)、C2 (`Exit` 吸收态)、C4 (`AllParked` 完整性, 含 `Paused` 下 `retires = {}` 且所有 `Core` 归属 `VmmMain`)、C5 (全 Worker 停靠后 `retires` 不增)、C6 (`vmm-main` 轮询 grace 时不处于 online)、C7 (抢占合流后不回头)、C8 (`host_memory_unmapped => AllExited`)、C9 (每个请求及等待者必且仅回复一次)、C10 (`Pausing` 期间已归还 `Core` 的 Worker 不被重新激活)、C11 (`Pausing` 下 `WaiterTimeout` 只回复到期等待者且不改变机器状态与目标槽)、C13 (`Busy` 中 `PowerOffVm` 等被拒绝请求不改变状态)、C14 (`Resume` 中止回到 `Running` 后的完整性).
  - **活性 (Liveness, 配合分层弱公平 WF 假设)**:
    - (a) 在定时器弱公平假设下, 每个 `Pause` 等待者最终都得到应答 (完成、被关机打断、被 `Resume` 中止或自身超时报告);
    - (b) 在 Worker 排空、投影撤销响应 (C12) 与 retire 推进的弱公平假设下, `Pausing` 最终进入 `Paused`、被 `Resume` 中止回到 `Running` 或被关机抢占进入 `Stopping`;
    - (c) 一旦收到 `ShutdownVmm` (或进入 `Stopping`), 在定时器/线程退出弱公平下系统最终抵达终态 (`Exited` 或配置 `error_hold` 下的冻结态);
    - **对 Worker 卡死的边界说明**: 模型不要求 Worker 永久卡死时 `Pausing` 能结束. 环境中的 Worker 可以不满足公平性 (模拟底层存储卡死), 此时仅有性质 (a) 成立 (每个等待者仍在超时上界内收到回复, VM 保持 `Pausing` 直至被 `Resume` 中止或 `ShutdownVmm` 抢占).
    - 类似 `Q5Retire.tla`, 同步构造**故意破坏约束的负例配置**验证规约检错能力, 至少覆盖: (a) 单次收敛不走循环或 `Pausing` 不服务慢路径 (预期死锁或违反 C4); (b) 允许 `Pausing` 期间慢路径副作用直接借出 `Core` 激活 Worker (预期 TLC 给出违反 C10 或 C4 的最短反例); (c) `Pausing` 超时后直接退回 `Running` 或转入 `Stopping` (预期 TLC 给出违反 C11 的最短反例); (d) `Idle` 的 Worker 不响应投影撤销命令 (预期 `Pausing` 无法收敛, TLC 报告活性违反); (e) `Resume` 中止时漏回剩余等待者 (预期违反 C9); (f) `PowerOffVm` 在 `Busy` 中被接受并改变状态 (预期违反 C13).
- **推荐模型规模**: `N = 2` 个 vCPU, `M = 1` 个 Worker, `MaxFrags = 2`, `MaxRetires = 2`, `MaxWaiters = 2`. 该规模已足够暴露多核交错、跨页多段 MMIO 收敛、Worker 与 retire 竞态、多等待者超时/中止以及 `Busy -> Stopping` 合流, 同时保持 TLC 状态空间在秒级可穷尽范围内.
- **明确抽象掉与排除的内容**:
  - 抽象掉: 具体 x86 寄存器/MSR 位域、HTTP/UDS 字节流序列化、具体宿主机时钟值与 TSC/LAPIC/PIT2 细节 (时间锚点采集与 PIT 停表只建模为 Stage 2 的一个原子动作);
  - 排除在本步之外: 跨进程所有权移交协议 `HandoverCommit.tla` 留作独立规约, 不混入 `QuiesceAndStop.tla`.

---

## 8. 对 `docs/lifecycle.md` 的修订建议

本步不直接修改 `docs/lifecycle.md`; D1-D6 核心并发与状态决策均已落定, 待时钟专题拍板并完成第 2 步 TLA+ 检验后, 建议对 `docs/lifecycle.md` 做以下针对性修订:

1. **§2 (`状态按维度拆解`, `docs/lifecycle.md:21-92`)**:
   - 新增一节简要列出执行体角色 (`vmm-main`、`vcpu-N`、`worker-M`、`api-server`、信号任务)、各自持有的 `Owner` / 能力值, 以及 "等待图无环" 核心原则 (`vmm-main` 永不在函数栈内阻塞等待子执行体);
   - 对齐 §2.1/§2.2 状态表述与外部 `VmState` 投影 (D1 决定): 内部模型维持不变 (`Vmm::Owned { guest: Guest::Paused }` + `has_ever_run` 统一表示 "已构建" 与 "冷恢复完成"); 外部 `VmState = Configuring | Importing | Running | Pausing | Paused | Resetting | Stopping | ErrorHeld` (移除 `Built` 与常驻 `Stopped`, 其中 `Resetting` 为预留状态, 基线不出现), `Build` 与 `Start` 同时保留;
   - 更新 §2.2 状态图: `Owned --> Stopping` 触发条件中注明 `PowerOffVm` 仅在 `Running`/`Paused` 有效 (`Busy` 下拒绝); 新增 `Busy(Pausing) --> Running: Resume (abort)` 边.
2. **§3.1 (`整机层面互斥级变更`, `docs/lifecycle.md:97-105`)**:
   - 明确 Stage 1 静止的完整三项前置条件: 全核经单循环收敛至 `-EINTR` (`Parked`) + 全 Worker 排空在途 `io_uring` 并按值归还 `Core` (写租约已完成标脏) + 内存 `pending_retires == 0`;
   - 将 Stage 2 写为 "采集时间锚点 (`KVM_GET_CLOCK` + 各核本地 TSC) + PIT 停表 (`mode = 0xff`)", 完整状态提取延迟到首次导出时经 `Paused<Live>` -> `Paused<Frozen>` 缓存 (D3(a) 已决);
   - 细化 "超时/中止的含义": 对 `Pausing`, 默认 1 分钟超时仅向对应等待者报告超时 (附滞后诊断) 而 VM 继续尝试暂停, 重复 `Pause` 挂为新等待者, `Resume` 可显式中止回到 `Running`; 不再默认按整机故障转入 `Stopping` / `ErrorHeld`; `ResetVm` 的超时语义留待 0.2+ 落地原地复位时讨论;
   - 说明 `Busy(Pausing | Resetting)` 仅由 `ShutdownVmm`/信号与 guest 退出 (致命退出、S5、Exit 策略下的复位) 抢占合流 (经 `RunTarget::Exit`, 全部挂起等待者经 `ReplyToken` 回复 `InterruptedByShutdown`), 而 `PowerOffVm` 直接拒绝.
3. **§3.2 (`领域级变更`, `docs/lifecycle.md:106-114`)**:
   - 补充与内存子系统的耦合规则: `Pausing` 不强行回滚在途 retire, 全 Worker 停靠后 retire 集合单调递减并自然收敛; 基线中 vCPU 不注册 QSBR 读者, `vmm-main` 不在 `online` 态等待/轮询 grace.
4. **§4.1 (`操作清单与演进规划`, `docs/lifecycle.md:141-152`)**:
   - 将 `PowerOffVm` 的有效状态范围从 "仅 `Vmm::Owned`" 细化为 "`Vmm::Owned` 且非 `Busy`".
5. **§4.2 (`Vmm::Stopping` 与时序无关的 `ExitFacts`, `docs/lifecycle.md:153-177`)**:
   - 明确 `AllExited` 证明与 `HostMemory` 释放的门控关系: 仅取得 `AllExited` 且释放设备/`KvmVm` 后才允许 `munmap`; 触发 `StoppingTimeout` 时严禁 `munmap`, 交由进程退出由内核原子回收地址空间;
   - 补充 "`Owner::drop` 零刷盘、零共享硬件重置、零路径 `unlink`、零无界阻塞" 铁律与 `into_stopping` / `commit_handover` / `into_error_held` 三路按值分流.

---

## 9. 决策台账与后续项

### 9.1 已决事项

| 编号 | 决定 | 日期 |
| :--- | :--- | :--- |
| D1 | 不受现有 `crates/api` 约束. 内部用 `Vmm::Owned { guest: Guest::Paused }` 加 `has_ever_run` 统一表示 "已构建" 与 "冷恢复完成"; 外部 `VmState` 移去 `Built` 与常驻 `Stopped` (终结原因由退出报告承载), 定为 `Configuring`、`Importing`、`Running`、`Pausing`、`Paused`、`Resetting` (预留, 基线不出现, 不进入并发规约)、`Stopping`、`ErrorHeld`; 同时保留 `Build` (`Configuring` -> `Owned::Paused`) 与 `Start` (`Configuring` 下等价于 `Build` + `Resume`, `Owned::Paused` 下等价于 `Resume`) | 2026-12-14 |
| D2 | 采用 Worker 线程与 `io_uring` 跨 `Pause`/`Resume` 常驻停靠、`Core` 作为权限包按值借还、仅在 `Stopping`/`Handover` 退出线程 | 2026-12-14 |
| D3(a) | 暂停时只立即采集时间锚点 (`KVM_GET_CLOCK` + 各停靠 vCPU 本地 TSC) 并对 PIT 停表; 完整 `FrozenKvmState` 延迟到首次导出, 经 `Paused<Live>` -> `Paused<Frozen>` 提取并缓存 (`Resume` 按值消耗 `Paused<*>` 使缓存作废) | 2026-12-14 |
| D3(b)(c) | 暂行方案: 冻结虚拟时间 + `PIT2` 停表 (`mode = 0xff`) + 用户态修正, 暂不启用 `KVM_CAP_SPLIT_IRQCHIP`; 细节另开 x86 时钟专题处理 | 2026-12-14 |
| D4 | `ShutdownVmm` (含信号) 与 guest 致命退出在 `Busy(*)` 中抢占合流进入 `Stopping`; `PowerOffVm` 在 `Busy(*)` 中直接拒绝 (`Err(Busy)`); 暂停或复位撞上在途内存 retire 时等其自然收敛, 不强行回滚 | 2026-12-14 |
| `Busy` 中 guest S5 / 复位 | guest 正常退出 (ACPI S5) 与 `RebootPolicy::Exit` 策略下的 guest 复位在 `Busy(*)` 中按 guest 退出统一抢占合流进入 `Stopping` | 2026-12-14 |
| D5 | 采用 `Owner::drop` 无副作用铁律 (零刷盘、零共享硬件重置、零路径 `unlink`、零无界阻塞), 并由 `AllExited` 证明门控 `HostMemory` `munmap` (`StoppingTimeout` 时跳过 `munmap` 直接退出进程) | 2026-12-14 |
| D6 | `VmSpec` 中提供显式 `RebootPolicy`, 基线只落地 `Exit`; 原地 `ResetVm` 与 `RebootPolicy::Reset` 推后到 0.2 及以后; 设备层区分传输级复位与整机复位, 等 `ResetVm` 落地时再细化 (`Resetting` 仅在外部 `VmState` 预留, 不进入并发规约) | 2026-12-14 |
| `Pausing` 超时语义 | 默认仅向调用方报告 `Err(PauseTimedOut { lagging })`, 机器状态与目标槽不变, VM 继续尝试暂停 | 2026-12-14 |
| `Pausing` 中 `Resume` 中止 | 允许在 `Busy(Pausing)` 中接收 `Resume` 作为显式中止, 等价于从部分停靠状态执行恢复路径并回到 `Running`, 剩余等待者回复 `Err(PauseAborted)` | 2026-12-14 |
| `Pausing` 中重复 `Pause` | `Busy(Pausing)` 中重复收到 `Pause` 时挂到同一次暂停上作为新等待者, 各自维护独立截止时间 | 2026-12-14 |
| `Pausing` 默认超时 | 默认超时 1 分钟; 不提供单个请求的超时覆盖 (调用侧已有 `VmmClient::call_timeout`) | 2026-12-14 |
| `Pausing` 超时策略 | 暂不提供可替换的超时策略 | 2026-12-14 |
| fixed buffer `memlab` 探针 | `io_uring` fixed buffer 的 `memlab` 探针推后到后续性能优化阶段 | 2026-12-14 |
| S1-S8 | 规约第 1 步发现的 8 处歧义按 `docs/drafts/step2.md` §6.2 的建议确定, 已改入本文 §2.2、§4 与 §7.1 | 2026-12-19 |
| M-a / M-b / M-c / fixed buffer | 内存侧决定: 基线 vCPU 不注册 QSBR 读者; `online` 态不得等待/轮询 grace; 全 Worker 停靠后 retire 单调递减; fixed buffer 建模为长期 pin 投影纳入统一 retire (`Idle` Worker 仍响应撤销) | 2026-12-14 |

### 9.2 仍待确认

1. **x86 时钟专题**: 研究进行中, 产出 `docs/drafts/clock-survey.md`, 用户直接阅读后拍板 (覆盖 D3(b)(c) 暂行方案的精确 ioctl 序列、LAPIC 定时器暂停期到期修正、PIT `mode = 0xff` 停表实测与冷恢复时钟模式统一).
2. **API 契约的实现细节**: `ReplyToken` 与新错误种类 (`PauseTimedOut`、`PauseAborted`、`InterruptedByShutdown`、`Busy`、`ReplyDropped`) 在 `crates/api` 中的接口定义; D1 已定方向, 实现时再细化.

### 9.3 后续清理与合入项

- **已提交博客勘误**: `docs/blog/vmm-memory-6-publish-and-reclaim.md:73` 仍写道 "every vCPU thread and in-process device worker registers as a participant", 后续需按决定 M-a 修订为 "设备 Worker 与按需短暂 online 的 `vmm-main` 注册为 QSBR 读者; 基线中 vCPU 不解引用 guest HVA 故不注册".
- **旧草案对齐**: `docs/drafts/snapshot.md:24` 的 "单次 `KVM_RUN` 收敛" 措辞需在快照阶段修订为单循环收敛.
- **探针代码合入时机**: `crates/vmm/src/kvm/convergence_tests.rs` 与 `crates/vmm/src/kvm/mod.rs` 当前保留在工作区未提交, 待用户确认后单独作为一个逻辑 commit 合入 `main`.
- **启用 `io_uring` fixed buffer 前的 `memlab` 探针 (已决定推后)**: 未来作为性能优化引入前须实测确认: (a) `memfd`/shmem 区段能以长期 pin 方式注册; (b) pin 之后执行 `PUNCH_HOLE` 是否复现视图分裂; (c) 槽位更新/注销后 pin 的精确释放时机; 届时在 `crates/memory/src/retire.rs` 的 `Projection` 枚举中增加对应变体.

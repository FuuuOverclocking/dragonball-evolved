# 信号处理: 最佳实践与待定决策

> 状态: 调研草案 (2026-12-17). 除 §6 列出的已决项外, 决策延迟: 本文只固定原则与选项, 每个待定项注明触发决策的时机.
> 参考源码基线 (`.references/`): `qemu`、`firecracker`、`cloud-hypervisor`、`crosvm`、`linux`.
> 关联文档: `docs/drafts/lifecycle-concurrency.md` (§1 执行体、C7、D4), `docs/drafts/console.md` (`RawTerminalGuard`), `docs/crates.md` (seccomp 按线程角色).

---

## 0. 摘要

- 现状的骨架符合主流实践: 停机信号只是外壳转发给 `vmm-main` 的数据, 致命信号走独立的 crash log, vCPU kick 走线程定向的 `SIGRTMIN` + `immediate_exit`.
- 原先与最佳实践的主要差距在 **信号掩码**: 没有任何线程屏蔽信号, 正确性依赖各 handler 对 "落在任意线程" 的容错. S1 已决并实现: 三个停机信号在除专用 `signals` 线程外的所有线程屏蔽, 由该线程的 handler 接收.
- S1、S2、S3、S7 已决 (§6). 其余待定项都绑定到具体的后续里程碑, 现在决定缺乏依据.

## 1. 现状

| 类别 | 信号 | 位置 | 机制 |
| :--- | :--- | :--- | :--- |
| 停机 | SIGINT/SIGTERM/SIGHUP | `src/signals.rs` `ShutdownSignals` | 第一个线程创建前安装 `SA_SIGINFO` handler 并在主线程屏蔽, 全部线程继承; 专用 `signals` 线程只给自己解除屏蔽, 是唯一能接收它们的线程; handler 把 (signo, pid, uid) 写入 pipe, `signals` 线程读出后记录发送者并写 `watch<BTreeSet<HostSignal>>`; `vmm-main` 折算为 `StopCause::Host(Signal(_))` |
| 致命 | SIGSEGV/BUS/ILL/FPE/ABRT/SYS | `crates/logger-backend/src/crash.rs` | 栈上格式化写预留 fd, 等写线程 100ms, 恢复 `SIG_DFL` 并 `raise` |
| kick | `SIGRTMIN` | `crates/vmm/src/kvm/kick.rs` | `pthread_kill` 定向; handler 只写本线程 TLS 指向的 `immediate_exit`; TLS 为空时无操作 |
| 其余 | SIGPIPE | Rust std | 进入 `main` 前已设 `SIG_IGN` |
| 其余 | SIGXFSZ | `src/init.rs` `init` | `SIG_IGN`, 写超 `RLIMIT_FSIZE` 时返回 `EFBIG` |
| 其余 | SIGXCPU/SIGQUIT/SIGCHLD/SIGWINCH | - | 内核默认 |

线程: 主线程 (进程外壳, tokio `local`)、`signals`、`api-server`、`vmm-main` (独立 `local` 运行时)、`vcpu-N`、日志写线程. 除 `signals` 线程外, 所有线程都屏蔽 SIGINT/SIGTERM/SIGHUP, 其余信号不屏蔽 (vCPU 线程显式 `unblock_signal(SIGRTMIN)`).

## 2. 参考实现对照

| | QEMU | Firecracker | Cloud Hypervisor | crosvm | 本项目 |
| :--- | :--- | :--- | :--- | :--- | :--- |
| SIGINT/TERM/HUP | 异步 handler 记录 signo 与发送者 pid, 主循环停机 (`os-posix.c:52`) | 只处理 SIGHUP (立即 `_exit`); SIGTERM/INT 走默认终止 | 启动前全线程屏蔽 SIGTERM/INT (`cloud-hypervisor/src/main.rs:822`), 专用线程迭代并写 `exit_evt` (`vmm/src/lib.rs:1081`) | 未处理, 停机走控制 socket | 专用线程: 其余线程屏蔽, 只有它接收, handler 写 pipe |
| 线程掩码 | 新线程默认屏蔽除 SEGV/FPE/ILL 外的全部信号 (`util/qemu-thread-posix.c:441`); 主线程 signalfd 收 SIGIO/ALRM/BUS/WINCH (`util/main-loop.c:88`) | 不屏蔽 | 只屏蔽所处理的信号, 由专用线程解除 | SIGCHLD 用 signalfd | 只屏蔽所处理的信号, 由专用线程解除 (同 Cloud Hypervisor) |
| vCPU kick | SIGUSR1 + `immediate_exit` (`accel/kvm/kvm-all.c:3311`, `:3977`) | `SIGRTMIN` + `immediate_exit` | `SIGRTMIN` + `immediate_exit` | `SIGRTMIN`, handler 用 `try_with` 读 TLS (`sys/linux/vcpu.rs:187`) | `SIGRTMIN` + `immediate_exit` |
| 致命信号 | 默认 | handler 记 metrics 后以专用退出码 `_exit` (`vmm/src/signal_handler.rs`) | seccomp 为 Trap 时处理 SIGSYS | 默认 | crash log 后恢复默认并 re-raise |
| SIGXFSZ/XCPU | 默认 | 致命, 专用退出码 | 默认 | 默认 | XFSZ 忽略, XCPU 默认 |
| SIGPIPE | 忽略 (`os-posix.c:49`) | handler 只计数 | Rust 默认忽略 | Rust 默认忽略 | Rust 默认忽略 |
| SIGBUS | MCE 注入 guest (`system/cpus.c:323`) | 致命 | 默认 | 默认 | 致命 |
| SIGCHLD | - | - | `SIG_IGN` (`main.rs:819`) | signalfd | 无子进程 |

观察:
- kick 机制四家一致, 本项目也一致, 无需再议.
- 停机信号的处理分两派. Firecracker 和 crosvm 不处理 SIGTERM, 把优雅停机完全交给 API; QEMU 和 Cloud Hypervisor 处理. 本项目选择处理, 理由是 D4/C7 已把信号列为单调抢占源, 而且端到端测试依赖它.
- 掩码策略分歧最大. QEMU 最严格 (默认全屏蔽), Cloud Hypervisor 居中, Firecracker 最宽松. 本项目采用 Cloud Hypervisor 的专用线程 (S1).

## 3. 已可确定的原则

这些原则不需要等待决策. 现状已满足的标注 "现状", 后续改动不得破坏.

- **P1 handler 只做 async-signal-safe 操作**: 写原子量、写 fd、`raise`、`nanosleep`; 不加锁、不分配、不走日志队列. (现状)
- **P2 信号是外壳的机制, VMM 只见数据**: `vmm` crate 不注册停机信号, 只接收 `HostSignal`. 测试通过 `SignalForwarder` 注入. (现状)
- **P3 停机通道独立于请求队列**: 集合只增, 合并幂等, 发送不阻塞, 请求队列满载时不被挤占 (C7 的通道前提). (现状)
- **P4 正确性不依赖信号落在哪个线程**: 任意线程收到任意异步信号都不能破坏状态. 停机信号靠掩码满足, 只投递到 `signals` 线程 (S1); kick 和致命信号是线程定向或同步信号, 靠 handler 容错满足.
- **P5 kick 线程定向**: `pthread_kill` + `immediate_exit`, 只在 `EINTR` 清零; 解绑先于 TLS 清空. (现状)
- **P6 同步致命信号不得屏蔽**: 屏蔽同步产生的 SIGSEGV/BUS/ILL/FPE 时内核会直接强杀, handler 不会运行. 致命路径记录后恢复默认并 re-raise, 保留 core dump 和 `WIFSIGNALED`. (现状)
- **P7 停机时长有界, 且小于上层强杀时限**: `STOPPING_TIMEOUT` (10s) 加上排空与日志刷写, 必须小于 supervisor 发 SIGKILL 前的等待 (如 systemd `TimeoutStopSec` 默认 90s). (现状)
- **P8 进程级信号状态跨 exec 继承**: 掩码和 `SIG_IGN` 都会传给子进程. `std::process::Command` 会在子进程里清空掩码并复位 SIGPIPE, 但不复位 SIGXFSZ 的 `SIG_IGN`; 自行 `clone`/`exec` 时必须自己复位.
- **P9 SIGQUIT 保持默认**: 留给运维获取挂死进程的 core dump, 不当作停机信号.

## 4. 待定决策

### S1 信号掩码与接收方式 (已决: 专用信号线程)

- 问题: 进程级信号可能落到任意线程.
  - 落在 vCPU 上: `KVM_RUN` 返回 `EINTR`, 产生一次多余的 `Interrupted`. 无害, 但让 "`Interrupted` 只来自 kick" 不成立, 并且干扰将来的退出统计.
  - 落在 Worker 上 (Step 3): `io_uring_enter`/`epoll_wait` 可能返回 `EINTR`. Worker 必须处理, 否则变成局部故障.
  - tokio 的 self-pipe 拿不到 `siginfo`, 无法像 QEMU 那样记录发送者 pid/uid.
- 选项:
  - **A 不屏蔽**, 靠 handler 容错 (原状).
  - **B 全线程屏蔽 + signalfd**: 在第一个线程创建前屏蔽, 新线程自动继承; 主线程读 signalfd, 可得到 `ssi_pid`/`ssi_uid`.
  - **C 只有主线程不屏蔽**: 主线程会持续创建新线程 (日志、`vmm-main`、`api-server`、tokio 阻塞线程池), 它们都继承主线程的掩码, 要在每个创建点补屏蔽, 不可行.
  - **D 专用信号线程** (Cloud Hypervisor 的做法): 第一个线程创建前在主线程屏蔽, 之后的线程全部继承; 再创建专用线程, 只给它自己解除屏蔽. 它利用了继承, 而 C 要对抗继承.
- 调试器约束 (gdb 17.1 实测):
  - ptrace 只在内核投递信号时产生 signal-delivery-stop. 屏蔽状态下由 signalfd 或 `sigwaitinfo` 取走的信号从不投递, gdb 看不到. 这与 `PTRACE_SEIZE` 无关, 而且 gdb 的 `run` 用的是 `PTRACE_TRACEME`.
  - `run` 下按 Ctrl-C, 终端把 SIGINT 发给前台的被调试进程 (发送者 pid 为 0); gdb 自己收到 SIGINT 时 (如 attach 场景), all-stop 模式执行 `kill(-pgrp, SIGINT)`. 两条路径都靠 SIGINT 的投递.
  - 因此 B 让 Ctrl-C 无法中断进入调试器, VMM 会直接停机; 只有 non-stop 模式的 `interrupt -a` (逐线程 `tkill(SIGSTOP)`) 可用.
- 决策过程: 最初选 B; 发现调试问题后, 曾改为 SIGINT 仿照 QEMU 走异步 handler、TERM/HUP 走 B. 两条路径风险高且不雅观, 最终选 D.
- 最终决定: D, 已实现 (`src/signals.rs`). 它同时满足三点:
  - 不打扰其他线程: 实测除 `signals` 外所有线程的 `SigBlk` 都是 `0x4003` (HUP、INT、TERM).
  - 调试友好: 信号真正投递到 `signals` 线程, 实测 gdb 显示 `Thread 4 "signals" received signal SIGINT, Interrupt.`, VMM 不停机.
  - 记录发送者: `SA_SIGINFO` handler 拿到 `si_pid`/`si_uid`, 三个信号一致.
- 实现要点:
  - `ShutdownSignals::install` 在 `init` 中先于日志初始化调用: 创建 pipe, 写端非阻塞并有意泄漏到静态原子变量 (与 crash log 的 `CRASH_FD` 同一做法), 安装 handler, 然后屏蔽.
  - handler 只把 12 字节记录 (signo, pid, uid) 写入 pipe. 小于 `PIPE_BUF` 的写是原子的, 记录不会被拆开; rustix 直接发起系统调用, 不碰 `errno`.
  - `ShutdownSignals::listen` 在 `vmm::start` 返回 `SignalForwarder` 之后创建 `signals` 线程. 之间到达的信号处于挂起状态, 线程解除屏蔽后立即投递, 不会丢.
  - `signals` 线程读取失败时 (写端从不关闭, 实际不可达), 把三个信号恢复为默认动作, 然后停在 `park` 中而不退出. 它是唯一能接收这些信号的线程, 留着它, 下一个信号就会按默认动作终止进程, 进程不会对停机信号失聪.
  - rustix 的 sigaction 与 sigprocmask 只在实验性的 `rustix::runtime` 中提供, 因此这部分沿用 libc, 与 crash log 的取舍一致.
- D 解决不了的: 同步信号 (SIGSEGV、SIGBUS、seccomp 的 SIGSYS) 只能在出错线程处理; 用 `tgkill` 定向发给已屏蔽线程的信号会一直挂在那个线程上; seccomp 为 `signals` 线程单列了一个很窄的角色.
- 调试提示: gdb 默认会在 vCPU kick 信号上停住, 需要 `handle SIG34 nostop noprint pass` (编号取决于 libc 的 `SIGRTMIN`).

### S2 SIGXFSZ (已决: 忽略)

- 默认动作是 core dump. 日志文件或磁盘镜像写超 `RLIMIT_FSIZE` 时, 整个 VMM 直接死亡.
- 选项: 忽略, 让 `write` 返回 `EFBIG`, 由设备或日志按局部故障处理 (符合 "局部故障就地隔离"); 或像 Firecracker 那样当作致命信号, 用专用退出码退出 (适合由 jailer 用 rlimit 作为策略开关的部署).
- 决定: 忽略, 已在 `src/init.rs` 实现. Step 3 的块设备后端需要把 `EFBIG` 当作局部故障处理.

### S3 SIGXCPU (已决: 保持默认)

- 软 CPU 时间上限的预警, 之后内核会发 SIGKILL.
- 选项: 新增 `HostSignal` 并入停机 (抢在 SIGKILL 前优雅停机); 只记录; 保持默认.
- 决定: 保持默认. 生产和开发环境几乎不会对 VMM 设置 CPU 时间上限, 不值得增加处理.

### S4 SIGSYS 与 seccomp 违规动作

- 选项: `SECCOMP_RET_KILL_PROCESS` (简单, 但没有现场); `SECCOMP_RET_TRAP` 产生 SIGSYS, 由 crash handler 记录 `si_syscall` 后 re-raise (Firecracker 和 Cloud Hypervisor 都支持).
- 若选 TRAP, crash handler 需要补充打印 `si_syscall`/`si_arch`. 各线程角色的规则都要放行 `rt_sigreturn`; crash 路径需要 `write`/`nanosleep`/`rt_sigaction`/`tgkill`; `vmm-main` 需要 `tgkill` (kick).
- 决定 (2026-12-23): `TRAP`, crash log 打印系统调用号后以 SIGSYS 终止. 已随 seccomp 实现 (`docs/drafts/seccomp.md` Q2).

### S5 SIGBUS 分类

- 现在一律致命. 实际有三种来源:
  - `BUS_MCEERR_AR`: guest 访问 hwpoison 页, KVM 向 vCPU 线程发送 (`arch/x86/kvm/mmu/mmu.c:3638`). QEMU 的做法是向 guest 注入 MCE, guest 隔离该页后继续运行.
  - `BUS_MCEERR_AO`: 内存故障预警, 进程可以选择忽略.
  - memfd 被截断或 hugetlb 池耗尽: VMM 自己访问 guest 内存时触发.
- 倾向: 基线保持致命, 但在 crash log 里区分 `si_code`. MCE 注入作为基线之后的 RAS 能力.
- 触发时机: 支持 hugetlb 或提出 RAS 需求时.

### S6 信号停机的退出状态

- 现状: 信号不算故障, 优雅停机后退出码为 0.
- 选项: 0; `128 + signo`; 完成清理后恢复默认并 re-raise, 让父进程看到 `WIFSIGNALED` (Unix 对 SIGINT 的传统礼仪, 使父 shell 知道子进程是被中断的).
- 触发时机: 对接上层 supervisor (如 kata shim) 并明确其对退出状态的期望时.

### S7 重复信号与升级 (已决: 不升级)

- 现状: 重复信号幂等, 停机时长由 `STOPPING_TIMEOUT` 兜底.
- 选项: 保持; 或者第二次 SIGINT 立即 `_exit` (方便开发调试, 但会绕过 C8 的 munmap 门控与日志刷写).
- 决定: 保持幂等, 不升级. P7 已保证停机有界.

### S8 SIGHUP 语义

- 选项: 停机 (QEMU、现状); 立即退出 (Firecracker); 重新打开日志文件 (守护进程惯例).
- 触发时机: 决定日志轮转方式时.

### S9 父进程死亡

- `PR_SET_PDEATHSIG` 可以避免上层崩溃后 VMM 成为孤儿. 已知陷阱: 它跟踪的是执行 fork 的那个父**线程**, 不是父进程, 父进程里的线程退出也会触发.
- 替代方案: 上层持有 pidfd 或 UDS 连接, 由 VMM 在连接断开时停机.
- 触发时机: 确定进程模型 (jailer、shim) 时.

### S10 终端相关信号

- console 进入 raw 模式后 `ISIG` 关闭, Ctrl-C 交给 guest, VMM 只能通过 `kill` 收到 SIGINT.
- `RawTerminalGuard` 需要在致命路径也还原 `termios`. `tcsetattr` 属于 async-signal-safe, 可以由 crash handler 读取预存的 `termios` 来还原, 但需要额外的全局状态.
- 后台作业设置终端属性会收到 SIGTTOU 并被停住.
- SIGWINCH 用于 virtio-console 尺寸同步 (Cloud Hypervisor `vmm/src/vm.rs:576`).
- 触发时机: 实现 console (`docs/drafts/console.md`) 时.

### S11 子进程回收

- 选项: SIGCHLD + signalfd (crosvm); `SIG_IGN` 自动回收 (Cloud Hypervisor); pidfd 逐个等待, 不依赖进程级 SIGCHLD.
- 倾向: pidfd. 它是 capability 风格, 不引入进程级状态.
- 触发时机: 出现第一个外部辅助进程时.

### S12 Handover 期间的信号

- D4/C7 规定信号单调抢占 `Busy(*)`. 但在 Handover 移交过程中, 被抢占可能使新旧进程都不持有 VM.
- 需要在 Handover 协议的 TLA+ 规约中明确: 信号是推迟到移交完成后处理, 还是中止移交后再停机.
- 触发时机: 编写 Handover 协议规约时.

## 5. 已接受的行为

- **配置文件模式下, 配置阶段收到 SIGTERM 以 1 退出**: 信号在 `configure_vmm` 或自动 `StartVm` 完成前到达时, `vmm-main` 在 `Configuring` 状态退出, `setup` 收到 `ShuttingDown` 而失败, 进程报告 "set up the VMM" 错误并以 1 退出. 视为特性: 配置没有完成, 把它报告为启动失败是合理的.

## 6. 决策记录

| 编号 | 决定 | 日期 |
| :--- | :--- | :--- |
| S1 | 停机信号由专用 `signals` 线程接收, 其余线程全部屏蔽 | 2026-12-17 |
| S2 | SIGXFSZ 设为 `SIG_IGN` | 2026-12-17 |
| S3 | SIGXCPU 保持默认动作 | 2026-12-17 |
| S7 | 重复信号保持幂等, 不升级为强制退出 | 2026-12-17 |
| - | 配置阶段的 SIGTERM 以启动失败退出, 不修改 (§5) | 2026-12-17 |

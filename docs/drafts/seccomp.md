# seccomp (草案)

> 状态: 方案待确认 (2026-12-23), 未实现. §2 的四项需要用户决定.
>
> 前置: `docs/drafts/signals.md` S4 (SIGSYS), `docs/drafts/threading.md` §5 (后台任务的线程).

目标: guest 攻破某个线程之后, 能对宿主做的事情尽量少. 不含 landlock, namespace, chroot 与降权, 它们由部署方或以后的 jailer 负责.

## 1. 能挡住什么

所有线程共用地址空间. 攻击者若能任意写内存, 就可以改写别的线程的栈, 借它的手发起系统调用. 所以:

- **真正的边界是所有线程规则的并集**. 并集里不能有 `execve`, `ptrace`, `connect`, `mount`, `bpf`, `io_uring_*`, `process_vm_*`, 也不能映射可执行内存 (`PROT_EXEC`).
- **按角色细分是纵深防御**: 被攻破的 Worker 或 vCPU 不能直接打开文件或创建线程, 要多绕一步. 值得做, 但不值得为它引入复杂的机制.
- seccomp 看不到指针指向的内容, 所以不能限制路径. 限制能打开哪些文件要靠 landlock 或 mount namespace.

## 2. 需要决定的问题

### Q1. 过滤器如何随线程继承

过滤器由子线程继承, 且只能越来越严. `vmm-main` 会创建 vCPU, Worker, `console` 与 `snapshot` 线程, 并打开内核镜像, 磁盘与快照文件.

| 方案 | 优点 | 问题 |
| :--- | :--- | :--- |
| **A. 每个线程一开始就装自己的过滤器; `vmm-main` 的规则包含它创建的所有线程的规则 (推荐)** | 每个线程只有一套规则, 与 VM 状态无关; 违规在测试中立刻暴露; 以后热插磁盘与 vCPU 不用改结构 | `vmm-main` 的规则较宽: 能打开文件, 能创建线程 |
| B. `vmm-main` 等 guest 第一次运行前再装 | 可以去掉建机才用的 ioctl | 保存快照仍要创建线程和文件, 热插拔还会把去掉的加回来; 解析内核与快照时没有保护 |
| C. 另设一个线程, 代 `vmm-main` 创建线程与打开文件 | `vmm-main` 的规则最窄 | 按 §1, 攻击者可以借用那个线程, 并集没有变小; 代码最多 |

`main` 在创建完 `vmm-main` 与 `api-server` 之后才装自己的, 所以 vCPU 只经过两层: `vmm-main` 的和自己的.

开销: 带参数检查的 `ioctl` 每层约 33 ns (本机实测), 每次 `KVM_RUN` 多约 70 ns, 而一次慢路径退出约 15 µs. 不检查参数的系统调用命中内核的缓存, 测不出开销.

### Q2. 违规时怎么办

| 动作 | 结果 |
| :--- | :--- |
| **`TRAP` (推荐)** | 出错线程收到 SIGSYS, crash log 记录线程名与系统调用号, 然后进程以 SIGSYS 终止 |
| `KILL_PROCESS` | 直接终止, 没有现场 |
| `ERRNO` | 系统调用失败但程序继续: 掩盖缺漏的规则, 也给攻击者继续尝试的机会 |

违规说明线程已被攻破或规则有缺漏, 都不能继续, 所以 Worker 违规也终止整个 VMM, 不当作局部故障.

配置放在进程级的 `[dragonball]`, 只能在启动时指定:

```toml
[dragonball]
seccomp = "enforce"     # 默认; "log": 放行并记入内核日志, 用来找缺漏; "off": 调试用
```

- crash log 要补上系统调用号 (`si_syscall`), 每个角色都要放行 crash log 自己用到的系统调用.
- 若 crash log 自己违规, 内核会改用默认动作终止进程, 不会死循环.

### Q3. 按哪些角色划分

实测每个线程用到的系统调用 (`strace`; 场景: 磁盘与两种控制台, 暂停, 保存, 恢复, 改日志级别, 电源键, 关机; 含线程启动时的约 8 个):

| 角色 | 个数 | 特有的 |
| :--- | :--- | :--- |
| vCPU | 16 | `ioctl` 只许 `KVM_RUN` 与读写 vCPU 状态的 15 种 |
| 磁盘 Worker | 19 | `preadv`, `pwritev`, `fdatasync`, `ppoll` |
| 控制台 Worker | 17 | `ppoll`, `read` |
| `console` | 14 | 只有 `write` |
| `vmm-main` | 30, 加上它创建的线程的 | `ioctl` 36 种, `openat`, `clone`, `memfd_create`, `tgkill` (只许本进程) |
| `snapshot` | 27 | `copy_file_range`, `sendfile`, `fsync`, `mkdir`, `rename` |
| `api-server` | 22 | `accept4`, `recvmsg`, `sendmsg`, `epoll_*` |
| `logger` | 16 | `openat` (只读), `read` |
| `signals` | 12 | `read`, `rt_sigreturn` |
| `main` | 装上之后约 20 | `clone` (退出时 tokio 创建的线程沿用它的规则), `unlink` |

推荐就按这张表划分, 并让 vCPU, 两种 Worker 与 `console` 不能打开任何文件. 这需要先去掉两处隐藏的 `openat`:

- **panic 时的回溯**: 现在由出错线程解析符号, 会读 `/proc/self/maps`, 可执行文件与 libc. 若不处理, Worker 的 panic 会从局部故障变成整个 VMM 被 SIGSYS 终止. 改为出错线程只记录地址, 交给 `logger` 线程解析.
- **glibc 的 `malloc`**: 第 9 个 arena 出现时读一次 `/sys/devices/system/cpu/online`, 落在哪个线程不确定. 启动时用 `mallopt(M_ARENA_MAX)` 设好上限就不再读 (已实测), 上限取与默认相同的 8 倍核数.

### Q4. 用什么生成 BPF

| 方案 | 优点 | 问题 |
| :--- | :--- | :--- |
| **A. `seccompiler` 0.5.0 (推荐)** | rust-vmm 的库, Cloud Hypervisor 在用; 约 1900 行, 只依赖 `libc` | 一个过滤器只有 "匹配" 与 "不匹配" 两种动作, 目前够用 |
| B. 自己写 | 可以控制比较顺序, 可以有多种动作 | 多一份安全相关的代码要验证, 眼下没有收益 |

## 3. 实现要点

- **位置**: `crates/seccomp` 只有机制 (规则类型, 编译, 安装, 三种模式), 不含 KVM 的内容. 规则表是纯数据, 放在创建线程的地方: `vmm` 管自己的线程, 根包管 `main`, `api-server`, `signals`; `logger` 的也由根包提供. 这与 `docs/crates.md` 目前的描述 (角色在 `seccomp` crate 里) 不同, 确认后一并修改.
- **先编译后安装**: 所有过滤器在启动时编译好, 失败就不启动. `vmm-main` 装不上时启动失败; 其他线程装不上按线程创建失败或 panic 的既有路径处理, 绝不在没有过滤器的情况下继续.
- **包含关系用测试保证**: 单元测试检查 `vmm-main` 的规则包含它创建的每个角色的规则. 否则子线程会被继承来的过滤器拦下.
- `clone` 与 `clone3` 都要放行: glibc 先试 `clone3`. 它的标志在指针后面, 无法检查, 所以能创建线程的角色也能 `fork`; 由于并集里没有 `execve`, 危害有限.

### 3.1 实测看不到, 但必须放行的

- vDSO 不可用时 (宿主的时钟源不是 TSC), 读时钟会变成 `clock_gettime`.
- 信号打断后的 `restart_syscall`, 以及 `rt_sigreturn`.
- 内存分配走到少见的分支时的 `brk`, `mremap`, `mprotect`.
- crash log 的路径: `write`, `clock_nanosleep`, `prctl(PR_GET_NAME)`, `getpid`, `gettid`, `rt_sigaction`, `rt_sigprocmask`, `tgkill`.

### 3.2 测试

- 现有的真实 guest 测试默认就在 `enforce` 下运行, 覆盖正常路径.
- 每个角色: 在子进程中装上过滤器, 发起一个不许的系统调用, 检查以 SIGSYS 终止, 并且 crash log 有线程名与系统调用号.
- 每个角色在过滤器下 panic, 检查 Worker 的 panic 仍是局部故障, 且回溯完整.
- 规则表只对当前 glibc 实测过. 换 libc 或升级依赖后, 先在 `log` 模式下跑一遍全部测试.

## 4. 实现顺序

1. 去掉隐藏的 `openat` (回溯与 `malloc`), crash log 记录系统调用号. 不依赖 seccomp, 可以单独提交.
2. `crates/seccomp`, 配置项, 以及 vCPU 与 Worker 的规则.
3. `vmm-main`, `snapshot`, `console`.
4. `main`, `api-server`, `signals`, `logger`.

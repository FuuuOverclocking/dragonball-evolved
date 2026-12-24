# seccomp

> 状态: 已实现 (2026-12-23), §2 的四项均采用推荐方案. 实现: `crates/seccomp` (机制), `crates/threads` (线程与规则).
>
> 前置: `docs/drafts/signals.md` S4 (SIGSYS), `docs/drafts/threading.md` §5 (后台任务的线程).

目标: guest 攻破某个线程之后, 能对宿主做的事情尽量少. 不含 landlock, namespace, chroot 与降权, 它们由部署方或以后的 jailer 负责.

## 1. 能挡住什么

所有线程共用地址空间. 攻击者若能任意写内存, 就可以改写别的线程的栈, 借它的手发起系统调用. 所以:

- **真正的边界是所有线程规则的并集**. 并集里不能有 `execve`, `ptrace`, `connect`, `mount`, `bpf`, `io_uring_*`, `process_vm_*`, 也不能映射可执行内存 (`PROT_EXEC`).
- **按角色细分是纵深防御**: 被攻破的 Worker 或 vCPU 不能直接打开文件或创建线程, 要多绕一步. 值得做, 但不值得为它引入复杂的机制.
- seccomp 看不到指针指向的内容, 所以不能限制路径. 限制能打开哪些文件要靠 landlock 或 mount namespace.

## 2. 决定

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

- crash log 记录系统调用号 (`si_syscall`), 每个角色都放行 crash log 自己用到的系统调用.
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

就按这张表划分. vCPU, 两种 Worker, `console`, `api-server` 与 `signals` 不能打开任何文件. 为此去掉了两处隐藏的 `openat`:

- **panic 时的回溯**: 解析符号要读 `/proc/self/maps`, 可执行文件与 libc. 若由出错线程来做, Worker 的 panic 会从局部故障变成整个 VMM 被 SIGSYS 终止. 所以出错线程只记录地址, 由 `logger` 线程解析 (`logger_backend::install_panic_hook`).
- **glibc 的 `malloc`**: 第 9 个 arena 出现时读一次 `/sys/devices/system/cpu/online`, 落在哪个线程不确定. 启动时用 `mallopt(M_ARENA_MAX)` 设好上限就不再读 (已实测), 上限取与默认相同的 8 倍核数.

### Q4. 用什么生成 BPF

| 方案 | 优点 | 问题 |
| :--- | :--- | :--- |
| **A. `seccompiler` 0.5.0 (推荐)** | rust-vmm 的库, Cloud Hypervisor 在用; 约 1900 行, 只依赖 `libc` | 一个过滤器只有 "匹配" 与 "不匹配" 两种动作, 目前够用 |
| B. 自己写 | 可以控制比较顺序, 可以有多种动作 | 多一份安全相关的代码要验证, 眼下没有收益 |

## 3. 实现要点

- **一张表**: `crates/threads` 列出进程的全部线程及各自的规则, 是查找 "有哪些线程" 的地方. 新增线程要在那里登记, 否则 clippy 报错. 例外是 tokio 运行阻塞任务的线程: `main` 用它们等待其他线程结束, 沿用 `main` 的过滤器.
- **过滤器是全局的, 不作为参数传递**: 过滤器只会收走权限, 不给予任何权限, 所以不需要用持有的值来表达. 逐层传递要改动从 `main` 到每个 `spawn` 之间的函数签名, 却换不来约束. `threads::init` 在创建第一个线程之前编译全部过滤器, 失败就不启动; 此后不再变化.
- **没有调用 `threads::init` 的进程不受限**: 单元测试因此不用改. 产品漏掉这一步, 由核对 `/proc` 的端到端测试发现.
- **装不上就终止进程**: 与违规时一致, 绝不在没有自己的过滤器的情况下继续. 此时线程要做的事还没有开始, 不能走它自己的故障路径. panic hook 先记下原因. `main` 装不上时, 启动失败.
- **KVM ioctl 的编号**: `vmm` 新用一个 ioctl 时, 要在 `threads` 里登记.
- **包含关系由构造保证**: `vmm-main` 的规则就是它自己需要的与它创建的每个角色的规则的并集, 不会漏掉谁. 否则子线程会被继承来的过滤器拦下.
- **`tgkill` 只许发给本进程**: 规则里写着进程号, 所以只能由要被限制的进程自己编译.
- `clone` 与 `clone3` 都要放行: glibc 先试 `clone3`. 它的标志在指针后面, 无法检查, 所以能创建线程的角色也能 `fork`; 由于并集里没有 `execve`, 危害有限.

### 3.1 实测看不到, 但必须放行的

- vDSO 不可用时 (宿主的时钟源不是 TSC), 读时钟会变成 `clock_gettime`.
- 信号打断后的 `restart_syscall`, 以及 `rt_sigreturn`.
- 内存分配走到少见的分支时的 `brk`, `mremap`, `mprotect`.
- crash log 的路径: `write`, `clock_nanosleep`, `prctl(PR_GET_NAME)`, `getpid`, `gettid`, `rt_sigaction`, `rt_sigprocmask`, `tgkill`.

### 3.2 测试

- 真实 guest 的测试默认就在 `enforce` 下运行, 覆盖正常路径. 其中一项从 `/proc` 检查三种模式下每个线程的过滤器个数.
- 每个线程 (`crates/threads/tests/confined.rs`, 遍历整张表): 在子进程中按产品里的创建关系启动它, 然后
  - 执行程序, 以及打开文件 (不许打开文件的角色): 以 SIGSYS 终止, crash log 有线程名与系统调用号;
  - panic: 只有这个线程结束, 且日志有带函数名的回溯.
- 装不上过滤器 (让内核对 `seccomp` 返回 `ENOMEM`): 进程以 SIGABRT 终止, 日志有原因.
- 规则表只对当前 glibc (2.43, x86-64) 实测过. 换 libc 或升级依赖后, 用 `seccomp = "log"` 运行, 从内核日志中找缺漏.
- 本机的容器不提供 `clone3`, 所以测试只走到 `clone`; `clone3` 是按 glibc 的已知行为放行的, 没有实测.

`/proc` 中可能还有名为 `kvm-nx-lpage-recovery` 的线程, 它属于 KVM, 只在内核中运行.

# QEMU (commit `e138ee8ccd`) 生命周期、静止收敛与移交提交协议调研报告

> 状态: M0 原始调研报告, 由研究子代理生成, 引用未全部人工核对.

本报告基于 `qemu` (commit `e138ee8ccd`), 逐项回答 `/code/dragonball-evolved/docs/drafts/lifecycle-research.md` 中的 Q1-Q6 与 Q8, 并提炼已知竞态补丁、死锁陷阱及对本项目 Typestate + 纯决策层架构的启示.

---

## 1. Q1: 状态空间、构建阶段与请求准入 (`RunState` vs `MachineInitPhase`)

### 1.1 扁平 `RunState` 状态机与 `runstate_transitions_def`

QEMU 未区分进程所有权层与机器执行层, 而是将启动、运行、暂停、快照、迁移、故障与停机混入单一扁平全局枚举 `RunState` (共 16 个状态, 定义于 `qemu/qapi/run-state.json:57-61`), 由全局变量 `current_run_state` 承载 (初始值为 `RUN_STATE_PRELAUNCH`, `qemu/system/runstate.c:73`):

- **构建与未启动态**: `prelaunch` (初态及 `-S` 未启动或复位回退态)、`inmigrate` (`-incoming` 等待迁入态).
- **活跃态 (`runstate_is_live`)**: `running` 与 `suspended` (ACPI S3 挂起态). 注意在 QEMU 中 `suspended` 被视为 live 状态, 因为虚拟时钟仍在走且设备/唤醒源保持活跃 (`qemu/include/system/runstate.h:91-98`).
- **常规/操作性暂停态**: `paused` (`stop` 命令或迁入后 `autostart=0`)、`debug` (GDB 断点)、`save-vm`、`restore-vm`、`finish-migrate` (迁移停机交接窗)、`postmigrate` (源端迁移完成驻留态)、`colo`.
- **异常/终结驻留态**: `shutdown` (启用 `-no-shutdown` / `shutdown=pause` 时的关机驻留态)、`internal-error`、`io-error` (块设备 `werror=stop`/`enospc` 暂停态)、`watchdog` (`watchdog=pause`)、`guest-panicked` (`panic=pause`).

合法转移表硬编码在二维布尔矩阵 `runstate_valid_transitions` 中, 由 `runstate_transitions_def` 初始化 (`qemu/system/runstate.c:84-231`). 状态转移函数 `runstate_set(new_state)` **不做准入拒绝, 而是对非法转移直接 `abort()` 崩溃整个 VMM 进程** (`qemu/system/runstate.c:234-253`). 为容忍强制状态覆盖, `vm_stop_force_state()` 甚至直接注释 "current state is forgotten forever" (`qemu/system/runstate.c:543-564`).

此外, 构建阶段实际由另一套正交的全局单向阶段枚举 `MachineInitPhase` 表达 (`NO_MACHINE -> MACHINE_CREATED -> ACCEL_CREATED -> LATE_BACKENDS_CREATED -> MACHINE_INITIALIZED -> MACHINE_READY`, `qemu/include/hw/core/qdev.h:1132-1158`), 推进逻辑位于 `qemu_init()` 与 `qdev_machine_creation_done()` (`qemu/system/vl.c:3826-3890`, `qemu/hw/core/machine.c:1741-1755`).

### 1.2 `-S` (`autostart=0`) 与 `-incoming` 的建模方式

1. **`-S` (`prelaunch` vs `paused`)**:
   - CLI 解析 `-S` 时仅将全局整型 `autostart` 置为 `0` (`qemu/system/vl.c:3191-3193`).
   - 正常冷启动在 `qmp_x_exit_preconfig()` 末尾完成机器构建与初始 `qemu_system_reset(SHUTDOWN_CAUSE_NONE)` 后, 若 `!incoming && autostart` 则调用 `qmp_cont(NULL)` 进入 `RUN_STATE_RUNNING`; 若带了 `-S` (`autostart == 0`), 则什么都不做, **停留在 `RUN_STATE_PRELAUNCH`** (`qemu/system/vl.c:2850-2866`).
   - 但若带 `-loadvm` + `-S`, `load_snapshot_resume` 传入旧 `runstate_get()` 即仍留在 `PRELAUNCH` (`qemu/system/vl.c:2841-2845`); 而若带 `-incoming` + `-S`, 迁入完成时却转入 **`RUN_STATE_PAUSED`** 而非 `PRELAUNCH` (`qemu/migration/migration.c:711-730`). 即 "未运行首条指令的已构建 VM" 与 "迁入待唤醒 VM" 在 QEMU 中分裂成了 `PRELAUNCH` 和 `PAUSED` 两个不同状态.
2. **`-incoming` 与旁路可变标志 `autostart`**:
   - CLI 解析 `-incoming` 时立即在参数解析期调用 `runstate_set(RUN_STATE_INMIGRATE)` (`qemu/system/vl.c:3584-3589`).
   - 在 `INMIGRATE` 期间若管控发送 QMP `stop` 或 `cont`, QEMU **不改变 `RunState`**, 而是偷偷改写全局变量 `autostart = 0` 或 `autostart = 1` (`qemu/monitor/qmp-cmds.c:60-64,104-106`, QAPI 注释亦不得不专门警告 `inmigrate` 自身无法表达迁移结束后是否自动运行, `qemu/qapi/run-state.json:19-24`).
   - 迁入完成后, `process_incoming_migration_bh()` 先检查源端发来的目标状态 `migration_get_target_runstate()`: 若源端原本是 live 态, 再看本地 `autostart` 决定调 `migration_block_activate() + vm_start()` (`RUNNING`) 还是 `runstate_set(RUN_STATE_PAUSED)`; 若源端原本非 live (如源端在 `PAUSED` 下迁移), 则忽略 `autostart` 直接 `runstate_set(global_state_get_runstate())` (`qemu/migration/migration.c:711-735`).

### 1.3 QMP 命令准入与泄漏到各 Handler 的 `runstate_check`

- **中心分发层只检查构建阶段与 OOB, 不检查 `RunState`**: `qmp_dispatch()` 仅检查 `QCO_ALLOW_OOB` (`qemu/qapi/qmp-dispatch.c:201-205`) 并调用 `qmp_command_available()` 检查 `phase_check(PHASE_MACHINE_READY) || (cmd->options & QCO_ALLOW_PRECONFIG)` (`qemu/qapi/qmp-dispatch.c:207-209`, `qemu/system/qdev-monitor.c:1222-1231`).
- **散落各处的 `runstate_check` 与隐式 `abort()` 风险**:
  - `qmp_cont()` 手工枚举了 `qemu_system_dump_in_progress()`、`runstate_needs_reset()` (`INTERNAL_ERROR` 或 `SHUTDOWN`)、`SUSPENDED`、`FINISH_MIGRATE`、`COLO`、`INMIGRATE` 等分支 (`qemu/monitor/qmp-cmds.c:67-118`, `qemu/system/runstate.c:265-269`), 却未显式拦截 `SAVE_VM` 或 `RESTORE_VM` (靠 BQL 串行化碰巧避开).
  - `qmp_migrate()` / `migrate_prepare()` 手工检查 `RUN_STATE_INMIGRATE`、`RUN_STATE_POSTMIGRATE`、`RUN_STATE_SAVE_VM` (`qemu/migration/migration.c:1796,2057-2065`).
  - `qemu_system_wakeup_request()` 手工检查 `!runstate_check(RUN_STATE_SUSPENDED)` (`qemu/system/runstate.c:912-916`).
  - `main_loop_should_exit()` 在处理 `reset` 后写了一串排除法 `if (!RUNNING && !INMIGRATE && !FINISH_MIGRATE) runstate_set(RUN_STATE_PRELAUNCH)` (`qemu/system/runstate.c:1054-1058`); 若此时恰处于 `SAVE_VM` (转移表中无 `SAVE_VM -> PRELAUNCH`, `qemu/system/runstate.c:158-160`), 将直接触发 `runstate_set` 的 `abort()`.

---

## 2. Q2: vCPU 暂停/静止协议、BQL、慢路径收敛与异步 I/O 排空

### 2.1 `vm_stop -> do_vm_stop -> pause_all_vcpus` 与 `kvm_cpu_exec` 全链路追踪

1. **发起 `vm_stop(state)` (`qemu/system/runstate.c:467-481`)**:
   - **若调用方本身是 vCPU 线程 (`qemu_in_vcpu_thread()`)**: 不能原地等待所有 vCPU 停止 (否则自锁), 只能调 `qemu_system_vmstop_request_prepare()` + `qemu_system_vmstop_request(state)` 把目标状态存入全局单槽 `vmstop_requested` 并唤醒主循环, 再调 `cpu_stop_current()` (`current_cpu->stop = true; cpu_exit(current_cpu)`) 后**直接返回 0 继续执行剩余设备模拟代码** (源码第 473 行留有长期未解的 `FIXME: should not return to device code in case vm_stop() has been requested`).
   - **若调用方为主线程 (持 BQL)**: 进入 `do_vm_stop(state, send_stop)` (`qemu/system/runstate.c:428-455`):
     1. 若旧状态 `runstate_is_live(oldstate)`: 记录 `vm_was_suspended`, `runstate_set(state)`, `cpu_disable_ticks()`.
     2. 若 `oldstate == RUN_STATE_RUNNING`: 调用 `pause_all_vcpus()`.
     3. 调用 `vm_state_notify(0, state)` 逆序通知所有设备与时钟监听器, 按需发送 QMP `STOP` 事件.
     4. 无论此前是否 live, 执行 `bdrv_drain_all()` 排空块层在途异步 I/O, 再执行 `bdrv_flush_all()` 落盘 (`qemu/system/runstate.c:446-452`).

2. **踢停与等待收敛 `pause_all_vcpus()` (`qemu/system/cpus.c:586-611`)**:
   - 先调 `qemu_clock_enable(QEMU_CLOCK_VIRTUAL, false)` 冻结虚拟时钟定时器并等待正在并发执行的 timer 回调结束 (`qemu/system/cpus.c:590`, `qemu/util/qemu-timer.c:159-172`).
   - 遍历所有 vCPU 调 `cpu_pause(cpu)`: 置 `cpu->stop = true` 并调 `cpu_exit(cpu)` (`qemu/system/cpus.c:555-563`).
   - `cpu_exit(cpu)` 先执行 **`qatomic_store_release(&cpu->exit_request, true)`**, 再调 `qemu_cpu_kick(cpu)` (`qemu/hw/core/cpu-common.c:77-82`):
     - 广播 `cpu->halt_cond` (唤醒用户态 HLT 睡眠线程), 再调 `cpus_kick_thread(cpu)` (`qemu/system/cpus.c:442-450`).
     - `cpus_kick_thread` 用 `cpu->thread_kicked` 做原子去重后发送 `pthread_kill(cpu->thread->thread, SIG_IPI)` (`qemu/system/cpus.c:424-436`).
     - vCPU 线程的 `SIG_IPI` 信号处理器 `kvm_ipi_signal` 被内核中断唤醒后, 执行 `qatomic_set(&cpu->kvm_run->immediate_exit, 1)` (`qemu/accel/kvm/kvm-all.c:3977-3983,3311-3314`).
   - 主线程释放 `replay_lock`, 在 `while (!all_vcpus_paused())` 循环中调用 **`qemu_cond_wait(&qemu_pause_cond, &bql)` 原子释放 BQL 并阻塞**; 每次被任一 vCPU 唤醒后还对所有 vCPU 重发一次 `qemu_cpu_kick(cpu)` (`qemu/system/cpus.c:600-606`), 全部 `cpu->stopped == true` 后还要再次 `bql_unlock() -> replay_mutex_lock() -> bql_lock()` 以维持 `replay_lock` 先于 `bql` 的锁序 (`qemu/system/cpus.c:608-610`).

3. **vCPU 侧慢路径 PIO/MMIO 完成与 `complete_userspace_io` 收敛 (`qemu/accel/kvm/kvm-all.c:3453-3643`)**:
   - `kvm_cpu_exec()` 在进入 `do { ... } while (ret == 0)` 内层循环前**先 `bql_unlock()`** (`qemu/accel/kvm/kvm-all.c:3464`).
   - 当 `KVM_RUN` 因 `KVM_EXIT_IO` 或 `KVM_EXIT_MMIO` 退回用户态时 (`3536-3552`), vCPU 在不持 BQL 的状态下进入 `address_space_rw`, 直到触达非 `lockless_io` 的设备 `MemoryRegion` 时才在 `prepare_mmio_access()` 中临时 `bql_lock()`, 访问完毕立即 `bql_unlock()` (`qemu/system/physmem.c:3242-3255,3296-3319`), 随后 `ret = 0` **继续留在 `do-while` 内层循环**.
   - **关键的 `complete_userspace_io` 收敛步**: 若在 PIO/MMIO 用户态处理期间主线程发起了 `cpu_pause`, 此时 `SIG_IPI` 可能已经在用户态到达并把 `immediate_exit` 置为 1, 或者 `SIG_IPI` 在 `KVM_RUN` 前到达. 下一轮循环顶部 (`3480-3488`):
     ```c
     if (qatomic_load_acquire(&cpu->exit_request)) {
         kvm_cpu_kick_self(); /* qatomic_set(&cpu->kvm_run->immediate_exit, 1) */
     }
     run_ret = kvm_vcpu_ioctl(cpu, KVM_RUN, 0);
     ```
     源码注释 (`3483-3486`) 明确指出: **KVM 要求在 IO exit 之后必须重新进入一次内核 `KVM_RUN` 以完成指令模拟 (`complete_userspace_io`, 如将 PIO IN / MMIO load 结果写回目标寄存器并推进 `RIP`, 或推进 `REP` 字符串 I/O 计数)**. 因为 `immediate_exit == 1`, Linux KVM 内核在执行完 `complete_userspace_io` 回调后、真正 `vcpu_run` 进 guest 之前看到 `immediate_exit`, 立即返回 `-EINTR`!
   - 收到 `run_ret == -EINTR` 后 (`3511-3517`), `kvm_eat_signals(cpu)` 将 `kvm_run->immediate_exit` 清零 (`3333-3335`), 设 `ret = EXCP_INTERRUPT` 并 `break` 跳出内层循环; 随后 `cpu_exec_end(cpu)`、`bql_lock()` (`3634-3635`), 回到外层 `kvm_vcpu_thread_fn` (`qemu/accel/kvm/kvm-accel-ops.c:50-59`).
   - 外层调 `qemu_process_cpu_events(cpu)` (`qemu/system/cpus.c:405-422`): 先在 `qemu_process_cpu_events_common` (注: 初次进入时 `cpu_thread_is_idle` 因 `cpu->stop == true` 返回 `false`, 见 `84-86`) 中清 `thread_kicked = false`, 调 `qemu_cpu_stop(cpu, false)` 置 `cpu->stop = false; cpu->stopped = true` 并 `qemu_cond_broadcast(&qemu_pause_cond)` 通知主线程 (`385-402`); 下一轮外层循环再次进入 `qemu_process_cpu_events` 时 `cpu_thread_is_idle` 因 `cpu_is_stopped(cpu) == true` 返回 `true` (`87-89`), vCPU 线程最终停靠在 `qemu_cond_wait_bql(cpu->halt_cond)` (`415`).

4. **块层与 AIO 排空 `bdrv_drain_all_begin/end` (`qemu/block/io.c:491-586`)**:
   - `bdrv_drain_all_begin()` 先对所有 `BlockDriverState` 递增 `quiesce_counter` 并通知外部客户端/virtio dataplane 停止提交新请求 (`bdrv_drain_all_begin_nopoll`, `491-516`), 然后调用 `AIO_WAIT_WHILE_UNLOCKED(NULL, bdrv_drain_all_poll())` 驱动主线程与 IOThread 的 `AioContext` 直至所有在途协程与 AIO 请求归零 (`538-543`).
   - 注意 `do_vm_stop` 调用的是 `bdrv_drain_all()` (`begin` + 立即 `end`, `qemu/system/runstate.c:446`, `qemu/block/io.c:581-586`), 即排空在途请求后立即解除 drained 区段 (靠 vCPU 已停与 `vm_state_notify(0)` 停住 virtio ioeventfd 来阻止新请求); 唯独在进程退出的 `qemu_cleanup()` 中调用了不配对 `end` 的 `bdrv_drain_all_begin()` 永久封死新请求 (`qemu/system/runstate.c:1161-1172`).

### 2.2 `cpus.c` / `kvm-all.c` 中可见的死锁规避技巧与历史竞态

1. **持 BQL 等待暂停必死锁, 但放锁引入状态撕裂**: 若 `pause_all_vcpus` 不通过 `qemu_cond_wait(&qemu_pause_cond, &bql)` 放开 BQL, 正在 `prepare_mmio_access()` (`system/physmem.c:3247`) 或 `kvm_cpu_exec()` 末尾 (`accel/kvm/kvm-all.c:3635`) 等待 `bql_lock()` 的 vCPU 永远无法前进. 但放开 BQL 的代价是: 在 `pause_all_vcpus()` 阻塞期间, 其他线程或底半部可能拿到 BQL 修改 `current_run_state` (见 `qemu/system/runstate.c:1050-1053` 的防御注释: `runstate can change in pause_all_vcpus() as iothread mutex is unlocked`)!
2. **`exit_request` (store-release) + `SIG_IPI` + `immediate_exit` 双重握手消除丢信号窗口**: 若只靠 `SIG_IPI` 打断 `KVM_RUN`, 当信号恰在用户态刚检查完条件、尚未执行 `ioctl(KVM_RUN)` 的指令窗口到达时, `KVM_RUN` 会阻塞在内核 `HLT` 中丢失唤醒. QEMU 通过先写 `exit_request = true` 再发信号写 `immediate_exit = 1`, 并在 `ioctl(KVM_RUN)` 前 acquire 读取 `exit_request` 补调 `kvm_cpu_kick_self()` (`qemu/accel/kvm/kvm-all.c:3480-3497`), 封闭了该竞态窗口.
3. **`thread_kicked` 去重标志引发的二次重踢 (`FIXME: is this needed?`)**: `cpus_kick_thread` 若见 `thread_kicked == true` 会直接跳过 `pthread_kill` (`qemu/system/cpus.c:426-428`), 而 vCPU 只有在退出到外层 `qemu_process_cpu_events_common` 时才清零 `thread_kicked` (`398`). 若前一次 kick 信号被吞而 vCPU 再次进入内层 `KVM_RUN`, 单次 kick 可能失效, 因此 `pause_all_vcpus` 循环每次被唤醒都盲目重踢所有 vCPU (`qemu/system/cpus.c:602-605`).
4. **`start_exclusive()` 与 BQL 交叉死锁**: `process_queued_cpu_work` 执行 `exclusive` 任务前必须先 `bql_unlock()` 再 `start_exclusive()` (`qemu/cpu-common.c:365-377`), 否则持 BQL 等待其他 vCPU `running == false`, 而其他 vCPU 正停在 MMIO 入口等 BQL, 形成环路死锁.
5. **在 `QEMU_CLOCK_VIRTUAL` 定时器回调内调 `pause_all_vcpus` 自死锁**: `qemu_clock_enable(QEMU_CLOCK_VIRTUAL, false)` 会同步 `qemu_event_wait(&tl->timers_done_ev)` (`qemu/util/qemu-timer.c:152-171`).
6. **`blk_exp_close_all()` 必须早于 `bdrv_drain_all`**: `qemu_cleanup()` 注释指出块导出协程可能 yield 在导出层上, 若先 drain 会永久卡死在 `blk_wait_while_drained()` (`qemu/system/runstate.c:1148-1154`).

---

## 3. Q3: 虚拟时钟、`kvmclock` 与 x86 寄存器/IRQChip 冻结及恢复偏序

### 3.1 `QEMU_CLOCK_VIRTUAL` 的双层冻结机制

1. **时间读数冻结 (`cpu_disable_ticks` / `cpu_enable_ticks`)**:
   - `QEMU_CLOCK_VIRTUAL` 底层调用 `cpus_get_virtual_clock() -> cpu_get_clock()` (`qemu/system/cpus.c:208-226`, `qemu/system/cpu-timers.c:74-101`).
   - 运行期 `cpu_ticks_enabled == 1`, 虚拟时间等于 `cpu_clock_offset + get_clock()` (宿主 `CLOCK_MONOTONIC`).
   - `do_vm_stop()` 调用 `cpu_disable_ticks()` (`qemu/system/runstate.c:436`, `qemu/system/cpu-timers.c:125-136`): 在 `vm_clock_seqlock` 与自旋锁保护下, 将当前虚拟时间累加固化进 `cpu_clock_offset` (及宿主 TSC 累加进 `cpu_ticks_offset`), 并将 `cpu_ticks_enabled` 置 `0`, 此后读取虚拟时钟恒定不变.
   - `vm_prepare_start()` 调用 `cpu_enable_ticks()` (`qemu/system/runstate.c:520`, `qemu/system/cpu-timers.c:107-118`): 执行 `cpu_clock_offset -= get_clock(); cpu_ticks_enabled = 1;`, **将暂停期间流逝的宿主机物理时间从偏移量中彻底扣除**. 快照/迁移通过 `vmstate_timers` 仅序列化固化后的 `cpu_ticks_offset` 与 `cpu_clock_offset` (`qemu/system/cpu-timers.c:220-234`).
2. **定时器回调冻结**: `pause_all_vcpus` / `resume_all_vcpus` 分别调用 `qemu_clock_enable(QEMU_CLOCK_VIRTUAL, false/true)` (`qemu/system/cpus.c:590,621`).
3. **`vm_state_notify(running, state)` 优先级正逆序通知**: 监听器按 `priority` 升序排列; `vm_start` (`running=true`) 时先正序执行全部 `prepare_cb` 再正序执行 `cb`; `vm_stop` (`running=false`) 时**逆序**执行全部 `prepare_cb` 再**逆序**执行 `cb`/`cb_ret` (`qemu/system/runstate.c:336-411`).

### 3.2 `kvmclock` 与 `KVM_KVMCLOCK_CTRL` 处理 (`qemu/hw/i386/kvm/clock.c`)

- **`vm_stop` (`running == false`, `205-222`)**:
  1. 若 `s->clock_valid` 已为 `true` 则直接返回 (保证暂停期间多次查询或多次 `savevm` 拿到同一确定时钟值, 不随宿主时间漂移, `207-209,217-221`).
  2. 记录 `s->runstate_paused = runstate_check(RUN_STATE_PAUSED)` (`211`).
  3. 调用 `kvm_synchronize_all_tsc()` (`213`, `qemu/target/i386/kvm/kvm.c:317-353`), 在所有 vCPU 上读取 `MSR_IA32_TSC` 存入 `env->tsc` 并标记 `env->tsc_valid = true`.
  4. 调用 `kvm_update_clock(s)` -> `kvm_vm_ioctl(KVM_GET_CLOCK)` 保存 `s->clock`, 并记录宿主是否支持 `KVM_CAP_ADJUST_CLOCK_STABLE` (`clock_is_reliable`, `104-156`), 最后置 `s->clock_valid = true`.
  5. **迁移停机窗口补偿技巧 (`kvmclock_pre_save`, `315-338`)**: 若迁移开始前 VM 并非处于 `PAUSED` (`!s->runstate_paused`, 例如 `RUNNING -> FINISH_MIGRATE`), 在发送最后一批脏页完毕、即将序列化非迭代设备状态的 `pre_save` 钩子中, **再次调 `kvm_update_clock(s)` 重读一次 `KVM_GET_CLOCK`**, 把 `vm_stop` 到 `pre_save` 之间发送剩余脏页消耗的停机时间计入 `kvmclock`, 避免热迁移后 guest 时钟落后数秒.
- **`vm_start` (`running == true`, `175-204`)**:
  1. 若 `!s->clock_is_reliable`, 则不信任保存的 `KVM_GET_CLOCK`, 改为调 `kvmclock_current_nsec(s)` 直接从 guest 物理内存中的 `pvclock_vcpu_time_info` 结构与 `env->tsc` 反推 guest 最后看到的纳秒时间 (`69-102,182-188`).
  2. 置 `s->clock_valid = false`, 调用 `kvm_vm_ioctl(KVM_SET_CLOCK)` 恢复内核 `kvmclock` (`190-197`); 同时每个 vCPU 的 `cpu_update_state` 监听器将 `env->tsc_valid` 重置为 `false` (`qemu/target/i386/kvm/kvm.c:858-865`).
  3. 若内核支持 `KVM_CAP_KVMCLOCK_CTRL`, 对每个 vCPU 通过 `run_on_cpu` 调用 **`kvm_vcpu_ioctl(cpu, KVM_KVMCLOCK_CTRL, 0)`** (`158-165,199-204`), 通知内核向 guest 的 `pvclock` 标志写入 `PVCLOCK_GUEST_STOPPED`, 防止 Linux guest 恢复执行瞬间触发 soft-lockup watchdog 报警.

### 3.3 `cpu_synchronize_all_*` 的惰性同步策略 (`vcpu_dirty`)

**重要事实**: QEMU 在 `vm_stop()` / `pause_all_vcpus()` 时**不会**调用 `cpu_synchronize_all_states()` 提取通用寄存器和 LAPIC! QEMU 用 `cpu->vcpu_dirty` 布尔标记维护用户态 `CPUX86State` 与内核 KVM 谁最新:

- **`cpu_synchronize_all_states()` (内核 -> 用户态 `kvm_arch_get_registers`, 置 `vcpu_dirty = true`, `qemu/accel/kvm/kvm-all.c:3213-3238`)**: 仅在真正需要读取或保存时**按需惰性调用**:
  1. 迁移/快照保存非迭代设备前: `qemu_savevm_state_non_iterable()` (`qemu/migration/savevm.c:1770`);
  2. 整机复位与 S3 唤醒前: `qemu_system_reset()` (`qemu/system/runstate.c:679`)、`pc_machine_wakeup()` (`qemu/hw/i386/pc.c:1672`);
  3. Crash dump、GDB 读寄存器、`cpu_dump_state`、guest crash 事件 (`qemu/dump/dump.c:1823`, `qemu/hw/core/cpu-common.c:97`, `qemu/accel/kvm/kvm-all.c:3604`).
- **三档写回 (`KvmPutState`, 用户态 -> 内核, 置 `vcpu_dirty = false`, `qemu/accel/kvm/kvm-all.c:3240-3303`)**:
  1. `KVM_PUT_RUNTIME_STATE`: `kvm_cpu_exec()` 重新进入 `KVM_RUN` 前若发现 `cpu->vcpu_dirty == true` 自动写回运行时子集 (不写 `MSR_IA32_TSC` 等有副作用的 MSR, `qemu/accel/kvm/kvm-all.c:3470-3476`, `qemu/target/i386/kvm/kvm.c:4268-4273`).
  2. `KVM_PUT_RESET_STATE` (`cpu_synchronize_all_post_reset`): 机器软/硬复位或 S3 唤醒完成后调用 (`qemu/system/runstate.c:743`, `qemu/hw/i386/pc.c:1674`), 额外写回 `MSR_IA32_FEATURE_CONTROL`、nested state、`MSR_IA32_TSC`、pvclock/Hyper-V/PMU MSR、`KVM_SET_MP_STATE` 以及重置 parked vCPU (`qemu/target/i386/kvm/kvm.c:4272-4450,5752-5830`).
  3. `KVM_PUT_FULL_STATE` (`cpu_synchronize_all_post_init`): 在机器首次初始化完成 (`qdev_machine_creation_done`, `qemu/hw/core/machine.c:1743`)、快照/迁移加载完成 (`qemu_loadvm_state` / `qemu_load_device_state`, `qemu/migration/savevm.c:2238,3220,3236`, 加载前先调 `cpu_synchronize_all_pre_loadvm` 标记 `vcpu_dirty = true` 防残留覆盖, `3148`) 及重建 `vmfd` (`qemu/system/runstate.c:741`) 时调用, 在 `RESET_STATE` 基础上再加 `kvm_arch_set_tsc_khz()` 与 Xen 状态 (`qemu/target/i386/kvm/kvm.c:5775-5792`).

### 3.4 x86 寄存器、IRQChip、PIT2、LAPIC 与 `TSC_DEADLINE` 的精确保存/恢复顺序

1. **提取/保存阶段 (内核副作用与顺序约束)**:
   - **`vm_stop` 阶段 (`vm_state_notify(0)`)**:
     - `kvmclock` 先同步所有 vCPU 的 `TSC` 并 `KVM_GET_CLOCK` (`qemu/hw/i386/kvm/clock.c:213-215`).
     - `kvm-pit` (`hw/i386/kvm/i8254.c:289-293,103-167`): 采样 3 轮校准 `kernel_clock_offset = QEMU_CLOCK_VIRTUAL - CLOCK_MONOTONIC`, 调用 `KVM_GET_PIT2`, 将内核基于 `CLOCK_MONOTONIC` 的 `kchan->count_load_time` 加上 `kernel_clock_offset` 转换为虚拟时钟基准的 `sc->count_load_time`, 并置 `s->vm_stopped = true`.
   - **每核寄存器提取 (`kvm_arch_get_registers`, `qemu/target/i386/kvm/kvm.c:5845-5924`)**:
     - 严格顺序: `KVM_GET_VCPU_EVENTS` (`5852`) -> **`KVM_GET_MP_STATE` (`5861`)** -> `KVM_GET_REGS` (`5866`) -> `XSAVE`/`XCRS` -> `SREGS2`/`SREGS` (`5881`) -> `KVM_GET_MSRS` (`5886`, 含 `TSC_DEADLINE`) -> `KVM_GET_LAPIC` (`5896`) -> `DEBUGREGS` -> `NESTED_STATE`.
     - **内核隐式副作用警告 (`5857-5860`)**: **`KVM_GET_MP_STATE` 在内核接收待处理的 `INIT`/`SIPI` 时会直接改写内核态 vCPU 的 `CS` 与 `RIP`!** 因此 `KVM_GET_MP_STATE` **必须**在 `KVM_GET_REGS` 和 `KVM_GET_SREGS` 之前调用, 否则保存下来的 `CS:RIP` 是旧值, 恢复后 AP 启动直接跑飞.
   - **板级中断芯片提取**: `kvm-ioapic` (`qemu/hw/i386/kvm/ioapic.c:56-77,146`) 与双片 `kvm-i8259` (`qemu/hw/i386/kvm/i8259.c:56-87,194`) 均在 `VMStateDescription::pre_save` 中调用 `KVM_GET_IRQCHIP`.

2. **恢复/加载阶段 (跨 ioctl 硬依赖偏序)**:
   - **Step 1 (`pre_loadvm`)**: `cpu_synchronize_all_pre_loadvm()` 置 `vcpu_dirty = true` (`qemu/migration/savevm.c:3148`).
   - **Step 2 (`VMState` 加载与 `post_load`, `qemu/migration/savevm.c:3150`)**:
     - `vmstate_timers` 恢复冻结态 `QEMU_CLOCK_VIRTUAL` 偏移 (`qemu/system/cpu-timers.c:220-234`).
     - `vmstate_apic_common` 标记了高优先级 `MIG_PRI_APIC` (早于 PCI 与普通设备, `qemu/hw/intc/apic_common.c:375`, `qemu/include/migration/vmstate.h:177`); 其 `post_load -> kvm_apic_put` 先写 `MSR_IA32_APICBASE` 再调 **`KVM_SET_LAPIC`** (`qemu/hw/i386/kvm/apic.c:138-161`), 将 LAPIC `LVT Timer` 模式 (如 `TSC_DEADLINE` 位) 写入内核.
     - `kvm-ioapic` 与 `kvm-i8259` 在各自 `post_load` 中调 **`KVM_SET_IRQCHIP`** (`qemu/hw/i386/kvm/ioapic.c:79-101`, `qemu/hw/i386/kvm/i8259.c:89-121`).
   - **Step 3 (`cpu_synchronize_all_post_init -> kvm_arch_put_registers(KVM_PUT_FULL_STATE)`, `qemu/migration/savevm.c:3220`, `qemu/target/i386/kvm/kvm.c:5740-5843`)**:
     1. 先单独写 `MSR_IA32_FEATURE_CONTROL` (`5753`, 确保复位/恢复时先退出 VMX root, 否则后续状态会被内核拒绝或失效, 见 `3944-3950`).
     2. 写 `SREGS2`/`SREGS` (`5761`, 必须在 `kvm_put_nested_state` 之前设置 `EFER.SVME`).
     3. 写 `NESTED_STATE` (`5768`).
     4. 调 `kvm_arch_set_tsc_khz` (`5781`, 必须在写 `TSC` 和 `TSC_DEADLINE` 前定好虚拟 TSC 频率).
     5. 写 `REGS`、`XSAVE`、`XCRS` (`5794-5808`).
     6. 调 `kvm_put_msrs` (`5809`), 写入 **`MSR_IA32_TSC`** (`4273`) 及 pvclock MSR, 但**故意不包含 `MSR_IA32_TSCDEADLINE`**.
     7. 调 `KVM_SET_VCPU_EVENTS` (`5819`) 与 `KVM_SET_MP_STATE` (`5825`).
     8. **最后单独调用 `kvm_put_tscdeadline_msr` 写入 `MSR_IA32_TSCDEADLINE` (`5832`, `3926-3942`)**: 因为 Linux KVM 内核在 `MSR_IA32_TSC_DEADLINE` 写路径中会检查 LAPIC LVT Timer 是否已处于 TSC-Deadline 模式 (由 Step 2 `KVM_SET_LAPIC` 设置), 且根据当前 `virtual_tsc_khz` (Step 3.4) 与当前 guest `TSC` (Step 3.6) 计算剩余到期时间并启动内核 `hrtimer`! 顺序一旦颠倒, 定时器中断将静默丢失导致 guest 永久卡死.
   - **Step 4 (`vm_start -> vm_state_notify(1)`)**:
     - `kvmclock` 调用 `KVM_SET_CLOCK` + 全核 `KVM_KVMCLOCK_CTRL` (`qemu/hw/i386/kvm/clock.c:193-204`).
     - `kvm-pit` 重新校准目标宿主机上的 `kernel_clock_offset = QEMU_CLOCK_VIRTUAL - CLOCK_MONOTONIC`, 通过 `kchan->count_load_time = sc->count_load_time - s->kernel_clock_offset` 把加载时间戳平移到当前宿主 `CLOCK_MONOTONIC` 时间轴后调用 **`KVM_SET_PIT2`** (`qemu/hw/i386/kvm/i8254.c:169-207,285-289`).

- **QEMU 惰性布尔标记暴露的潜伏 Bug (`-incoming -S`)**:
  `KVMPITState::vm_stopped` 初始为 `false` (`qemu/hw/i386/kvm/i8254.c:54`), 仅在 `vm_state_notify(0)` 时才置 `true` (`292`); `KVMClockState::runstate_paused` 也仅在 `vm_state_notify(0)` 时更新 (`qemu/hw/i386/kvm/clock.c:211,333`). 当目标端以 `-incoming ... -S` 启动并完成迁入停在 `RUN_STATE_PAUSED` 时, 从未经过 `vm_start` 也未调过 `vm_state_notify(0)`: 若用户在首次 `cont` 前查询 HMP `info pit` (触发 `kvm_pit_get`, `136` 行 `if (s->vm_stopped)` 为假) 或直接发起二次迁移/快照 (触发 `kvmclock_pre_save`, `333` 行 `if (!s->runstate_paused)` 为真), QEMU 会用目标端内核未初始化的 PIT/clock 覆盖掉刚迁入的正确状态!

---

## 4. Q4 & Q5: 并发触发器仲裁、故障驻留、停机析构与迁移/CPR 提交点协议

### 4.1 `main_loop_should_exit` 中的并发仲裁与事实覆盖丢失

QEMU 将控制面请求、guest 退出与宿主信号存放在 `system/runstate.c` 的一组离散全局标量中 (`qemu/system/runstate.c:76,566-575`):
`shutdown_requested`、`reset_requested`、`suspend_requested`、`powerdown_requested`、`debug_requested`、`wakeup_reason`、`vmstop_requested`、`shutdown_exit_code`、`shutdown_signal`、`force_shutdown`.

1. **后写直接覆盖先写 (并发事实丢失)**:
   - `qemu_system_shutdown_request(reason)` 直接执行非原子赋值 `shutdown_requested = reason;` (`qemu/system/runstate.c:976`), 异步信号处理器 `qemu_system_killed()` 也直接覆盖 `shutdown_requested = SHUTDOWN_CAUSE_HOST_SIGNAL;` (`960`), 唯独消费端 `qemu_shutdown_requested()` 用了 `qatomic_xchg` (`601-604`). 若 guest panic (`SHUTDOWN_CAUSE_GUEST_PANIC`) 与宿主信号或 QMP `quit` 并发到达, 后到达的 `ShutdownCause` 会静默覆盖先到达的原因; 且若前一个调用通过 `qemu_system_shutdown_request_with_code` 设了非零 `shutdown_exit_code` (`965-970`), 被覆盖后又可能残留错配的退出码 (`1036-1041`).
   - `qemu_system_vmstop_request(state)` 在 `vmstop_lock` 下直接赋值单槽变量 `vmstop_requested = state;` (`295-300`), 并发的块层 `RUN_STATE_IO_ERROR` 与设备/KVM `RUN_STATE_INTERNAL_ERROR` 会互相覆盖.
2. **硬编码轮询优先级 (`main_loop_should_exit`, `qemu/system/runstate.c:1018-1075`)**:
   每轮主循环按固定顺序串行检查:
   `debug_requested` (`1023`) -> `suspend_requested` (`1026`) -> `shutdown_requested` (`1029`, 若不暂停则**立即 `return true` 退出主循环**, 尚未处理的 `reset_requested` / `vmstop_requested` 直接丢弃) -> `reset_requested` (`1045`) -> `wakeup_requested` (`1060`) -> `powerdown_requested` (`1068`, 向 ACPI 注入电源键通知) -> `vmstop_requested` (`1071`).

### 4.2 `-no-shutdown` 与 `ErrorHeld` 等价物 (`io-error` / `internal-error` / `guest-panicked`)

QEMU 中对应本项目 `ErrorHeld` (保留现场不退出进程) 的机制有四处, 但语义碎片化:

| 机制 | 触发路径 | 进入状态 | `KVMState` 与内存现场 | 能否 `cont` 继续运行 | 如何退出进程 |
| :--- | :--- | :--- | :--- | :--- | :--- |
| `-no-shutdown` (`shutdown=pause`) | `main_loop_should_exit` 拦截关机请求 (`qemu/system/runstate.c:1033-1035`) | `RUN_STATE_SHUTDOWN` | 完整保留 (已刷盘) | 否 (`runstate_needs_reset()` 拒绝, 须先 `system_reset`) | QMP `quit` 或宿主 `SIGINT`/`SIGTERM`/`SIGHUP` (强行改写 `shutdown_action = POWEROFF`, `955` 及 `qemu/monitor/qmp-cmds.c:47`) |
| 块 I/O 错误暂停 (`werror=stop`/`enospc`) | IOThread/设备调 `blk_error_action` (`qemu/block/block-backend.c:2186-2213`) | `RUN_STATE_IO_ERROR` | 完整保留 | **能** (`qmp_cont` 清 `iostatus` 后 `vm_start`, `qemu/monitor/qmp-cmds.c:93-117`) | QMP `quit` 或宿主信号 |
| 内部致命错误 | KVM 寄存器同步失败/`KVM_RUN` 负返回等 (`qemu/accel/kvm/kvm-all.c:3226,3264,3639`) | `RUN_STATE_INTERNAL_ERROR` | 完整保留 (供 GDB/dump 排障) | 否 (`runstate_needs_reset()` 拒绝, 但允许 `system_reset` 后再 `cont`!) | QMP `quit` 或宿主信号 |
| Guest Panic 暂停 (`panic=pause`) | `KVM_SYSTEM_EVENT_CRASH` / `pvpanic` -> `qemu_system_guest_panicked` (`qemu/system/runstate.c:794-810`) | `RUN_STATE_GUEST_PANICKED` | 完整保留 | **能** (转移表居然允许 `GUEST_PANICKED -> RUNNING`! `182`) | QMP `quit` 或宿主信号 |

- **异步 `io-error` 与 `cont` 的竞态补丁**: `blk_error_action()` 在发 `BLOCK_IO_ERROR` QMP 事件前先锁住 `vmstop_lock` (`qemu_system_vmstop_request_prepare`), 发完事件再设 `vmstop_requested = RUN_STATE_IO_ERROR` (`qemu/block/block-backend.c:2199-2210`). 若管控在主循环消费 `vmstop_requested` 之前就看到 `BLOCK_IO_ERROR` 并立刻发来 `cont`, `vm_prepare_start()` 会发现 `runstate_is_running() && requested != RUN_STATE__MAX`, 于是吞掉挂起的停机请求并**凭空伪造一对 `STOP` + `RESUME` QMP 事件**发给管控以满足文档契约 (`qemu/system/runstate.c:494-509`).

### 4.3 本机正常停机收敛 (`qemu_cleanup`) 与悬挂内存处理

`qemu_default_main` 在 `qemu_main_loop()` 返回退出码后, 持 BQL 调用 `qemu_cleanup(status)` 再直接 `exit(status)` (`qemu/system/main.c:48-56`, `qemu/system/runstate.c:1138-1183`):
1. `gdb_exit(status)` -> `migration_shutdown()` -> `blk_exp_close_all()` -> `vm_shutdown()` (内部即 `do_vm_stop(RUN_STATE_SHUTDOWN, false)`, 完成踢停 vCPU、`vm_state_notify(0)`、`bdrv_drain_all()`、`bdrv_flush_all()`).
2. `bdrv_drain_all_begin()` (开启不关闭的终态 drain) -> `job_cancel_sync_all()` -> `bdrv_close_all()`.
3. 依次清理 `tpm`、`net`、`audio`、`monitor`、`chardev`、`display`.
4. **不 join vCPU 线程, 也不销毁 QOM 设备树或 `munmap` Guest RAM**: 注意 `1182` 行留有 `/* TODO: unref root container, check all devices are ok */`. QEMU 在正常退出时让所有 vCPU 线程停靠在 `halt_cond` 上, **从不调 `munmap` 释放 `RAMBlock`**, 直接靠进程 `exit(status)` 由 Linux 内核原子回收线程与地址空间 (从而天然避开了悬挂线程访问已 `munmap` HVA 的 UAF, 但如果 `pause_all_vcpus` 或 `bdrv_drain_all` 本身因内核/存储故障卡死, QEMU 完全没有 `StoppingTimeout` 超时逃生机制, 会永久挂死在 `qemu_cleanup` 中).

### 4.4 迁移与 CPR 热升级的精确提交点、回滚与零误刷机制

1. **Precopy 迁移提交点与脑裂防护 (`qemu/migration/migration.c`)**:
   - **进入停机交接窗**: `migration_completion_precopy()` 拿 BQL 调 `migration_stop_vm(s, RUN_STATE_FINISH_MIGRATE)`, 先把原状态备份到 `s->vm_old_state` 并刷盘 (`qemu/migration/migration.c:292-307,2925-2934`).
   - **源端释放共享存储写锁**: `migration_switchover_start()` 调用 `migration_block_inactivate() -> bdrv_inactivate_all()` (`qemu/migration/migration.c:2900-2910`, `qemu/migration/block-active.c:32-48`), **必须在发出 `QEMU_VM_EOF` 前完成**, 否则目标端收到 EOF 后激活磁盘会因文件锁冲突失败.
   - **状态发送与提交点判定 (`2940,2987-3002`)**:
     - `qemu_savevm_state_complete_precopy()` 发送最后脏页、调 `cpu_synchronize_all_states()`、发送非迭代设备状态与 `QEMU_VM_EOF` (`qemu/migration/savevm.c:1762-1810`).
     - 若开启了 `return-path`, `stop_return_path_thread_on_source(s)` 等待目标端返回确认 (`RP_MSG_SWITCHOVER_ACK` / RP 正常关闭); 若未开启 `return-path`, 仅检查本地发送流 `!qemu_file_get_error(s->to_dst_file)` (`2987-2994`).
     - 通过检查后, `migration_completion_end(s)` 将迁移状态置为 **`MIGRATION_STATUS_COMPLETED`** (`3278-3279`), 随后 `migration_iteration_finish(s)` 将源端 `RunState` 置为 **`RUN_STATE_POSTMIGRATE`** (`3532-3534`) --  此即源端逻辑提交点. 目标端则在 `process_incoming_migration_bh()` 中调用 `migration_block_activate()` 抢占磁盘锁并调用 `vm_start()` 正式接管执行 (`711-745`).
   - **提交点前的失败/取消回滚 (`3540-3581`)**:
     - 若在 `MIGRATION_STATUS_COMPLETED` 前失败或收到 `qmp_migrate_cancel` (`1533-1592`, postcopy 进入后禁止 cancel, `2227-2230`), `migration_iteration_finish()` 进入 `FAILING / CANCELLED / CANCELLING` 分支:
     - 第一步先调 **`migration_block_activate(&local_err)`** 重新激活块设备并拿回文件写锁 (`3543`). **关键脑裂栅栏 (`3544-3564` 注释)**: 若未开 `return-path` 时网络在最后关头断开, 目标端其实已收完数据并拿走了共享盘写锁启动了 VM, 此时源端的 `migration_block_activate()` 会因抢不到锁而失败! 源端据此识别出目标端已实质提交, **立即中止回滚、拒绝 `vm_start()`**, 保持停机等待管控裁决, 防止双写脑裂!
     - 拿回磁盘锁成功后, 触发 `MIG_EVENT_FAILED` 通知各设备回滚迁移准备态 (`3570`), 再根据备份的 `s->vm_old_state` 调 `vm_start()` (恢复到 `RUNNING`) 或 `runstate_set(s->vm_old_state)` (恢复到原 `PAUSED` 等非 live 状态, `3572-3580`).

2. **CPR 本地热升级 (`cpr-transfer` 与 `cpr-exec`) 的移交与提交点**:
   - **`cpr-transfer` (双进程跨 UNIX Socket `SCM_RIGHTS` 移交, 最接近本项目 `Handover`)**:
     - 源端 `qmp_migrate` 先调用 `cpr_state_save()` 通过专用 `cpr` UNIX socket 发送 `vmstate_cpr_state` (借助 `VMSTATE_FD` / `SCM_RIGHTS` 传递所有预注册的 VFIO/iommufd/memfd/vhost/chardev fd, `qemu/migration/cpr.c:39-50,276-319`, `qemu/migration/migration.c:2189-2207`), 然后半关闭写端 (`QIO_CHANNEL_SHUTDOWN_WRITE`) 并挂载 `G_IO_HUP` 监听 (`cpr_transfer_add_hup_watch`, `qemu/migration/cpr-transfer.c:80-90`).
     - 目标进程在 `qemu_init()` **创建任何设备之前**先调 `cpr_state_load()` 接收所有 fd 存入 `cpr_fds_hash` (`qemu/system/vl.c:3810-3815`), 初始化设备时通过 `cpr_find_fd` 直接复用移交来的 fd 而不重新打开路径 (`qemu/migration/cpr.c:204-217,407-427`), 监听好主迁移端口后调 `cpr_state_close()` 关闭 `cpr` socket 触发源端 `HUP` (`qemu/migration/migration.c:689-691`).
     - 源端收到 `HUP` 后在启动迁移线程前**直接调用 `migration_stop_vm(s, RUN_STATE_FINISH_MIGRATE)` 停机** (`qemu/migration/migration.c:4054-4060`), 随后走完主迁移流抵达 `MIGRATION_STATUS_COMPLETED -> RUN_STATE_POSTMIGRATE` 提交点.
   - **`cpr-exec` (原地 `execvp` 热升级, `qemu/migration/cpr-exec.c:43-194`)**:
     - 将 `vmstate_cpr_state` 写入匿名 `memfd` 并把 fd 号写入环境变量 `QEMU_CPR_EXEC_STATE` (`43-59`).
     - 当主迁移流完成触发 `MIG_EVENT_DONE` 时, 调度底半部 `cpr_exec_cb()` (`135-190`): 遍历所有保留 fd 清除 `FD_CLOEXEC` (`cpr_exec_preserve_fds`, `146`), 调用 **`execvp()`** (`149`). **`execvp()` 成功即不可逆提交点**; 若 `execvp()` 返回失败, 恢复 `FD_CLOEXEC`, 破例将状态从 `MIGRATION_STATUS_COMPLETED` 退回 `MIGRATION_STATUS_FAILED` (`160,166`), 发 `MIG_EVENT_FAILED`、重新激活块设备并 `vm_start()` 原地恢复运行 (`167-177`)!

3. **提交点之后源 QEMU 如何在退出清理时严防刷盘与破坏已移交 fd**:
   - **共享磁盘零误刷 (`BDRV_O_INACTIVE`)**:
     - 提交前 `bdrv_inactivate_all() -> bdrv_inactivate_recurse()` (`qemu/block.c:7051-7145`) 已完成最后一次刷盘与元数据落盘 (如 `qcow2_inactivate` 写回脏位图与 L1/refcount 并标记 clean), 随后置上 **`bs->open_flags |= BDRV_O_INACTIVE`** (`7075`) 并调用 `bdrv_refresh_perms()` 释放 POSIX 文件写锁 (`BLK_PERM_WRITE` / `BLK_PERM_RESIZE`, `qemu/block.c:2827-2829,2907-2909`, `qemu/block/file-posix.c:1022-1024`).
     - 提交后源端处于 `RUN_STATE_POSTMIGRATE`, 管控发 `quit` 触发 `qemu_cleanup()` 时:
       1. `vm_shutdown() -> do_vm_stop()` 因 `!runstate_is_live(POSTMIGRATE)` 跳过 vCPU/设备回调, 虽仍会调用 `bdrv_flush_all()` (`qemu/system/runstate.c:433,451`), 但因为自 inactivate 后没有任何新写入, `bdrv_co_flush()` 检查 `bs->flushed_gen == current_gen` 命中短路直接跳过刷盘 (`qemu/block/io.c:3094-3097`), copy-on-read 等路径亦检查 `BDRV_O_INACTIVE` 严禁写盘 (`1216`, `2004` 行 `bdrv_co_pwritev` 直接 `assert(!(bs->open_flags & BDRV_O_INACTIVE))`).
       2. `bdrv_close_all() -> qcow2_do_close()` 显式检查 **`if (!(s->flags & BDRV_O_INACTIVE)) qcow2_inactivate(bs);`** (`qemu/block/qcow2.c:2904-2906`), 绝不再向共享 qcow2 镜像刷写任何元数据头; `raw_handle_perm_lock` 也因 `BDRV_O_INACTIVE` 直接返回 0 不触碰文件锁 (`qemu/block/file-posix.c:1022-1024`).
   - **已移交设备 fd (VFIO / iommufd / vhost) 的静默释放与回滚对称性**:
     - **VFIO / iommufd**: 源端在 `MIG_EVENT_SETUP` 时先解绑旧 KVM `irqfd` (`vfio_cpr_set_msi_virq(..., false)`, `qemu/hw/vfio/cpr.c:269-281`, 若失败在 `MIG_EVENT_FAILED` 重新绑回), 在 `pre_save` 中仅解除旧进程虚拟地址绑定 (`VFIO_DMA_UNMAP_FLAG_VADDR`, `qemu/hw/vfio/cpr-legacy.c:20-35,86-96`, 失败时用 `VFIO_DMA_MAP_FLAG_VADDR` 恢复, `133-165`) 或移交 `iommufd` 进程归属 (`qemu/hw/vfio/cpr-iommufd.c:135-142`), 并在 `MIG_EVENT_DONE` 时主动关闭旧 `kvm-vfio` 设备句柄 (`qemu/hw/vfio/cpr.c:185-193`). 随后源进程退出时, **正因为 `qemu_cleanup()` 不做 QOM 设备树 unrealize**, VFIO 设备与容器的析构函数不会运行, 不会发起普通 `VFIO_IOMMU_UNMAP_DMA` 拆除 DMA 映射, 仅在 `exit()` 时由内核递减底层 `struct file` 引用计数 (目标进程已持有引用).
     - **vhost 反向保护**: 目标端在 `post_load` 接管 vhost owner 后若迁入失败 (`MIG_EVENT_INCOMING_FAILED`), 通过 `vhost_migration_notify` 主动调 `vhost_dev_try_release_owner` 归还所有权, 且注册 `atexit` (`vhost_exit_notify`), 确保失败退出的进程不会把共享 vhost fd 锁死 (`qemu/hw/virtio/vhost.c:76-105,1872-1878`).

---

## 5. Q6: 硬复位 (`ResetVm`)、重启策略与原地资源复用

### 5.1 `RebootAction` / `ShutdownAction` / `PanicAction` 策略路由

- 默认策略定义于 `qemu/system/runstate-action.c:16-18`:
  - `reboot_action = REBOOT_ACTION_RESET` (`-no-reboot` 或 `-action reboot=shutdown` 改为 `SHUTDOWN`, `qemu/system/vl.c:3511-3514`);
  - `shutdown_action = SHUTDOWN_ACTION_POWEROFF` (`-no-shutdown` 或 `-action shutdown=pause` 改为 `PAUSE`, `qemu/system/vl.c:3515-3518`);
  - `panic_action = PANIC_ACTION_SHUTDOWN` (支持 `pause`、`shutdown`、`exit-failure`、`none`, 可在运行期通过 QMP `set-action` 动态修改, `qemu/qapi/run-state.json:318-408`).
- 当 guest 触发复位 (`KVM_EXIT_SHUTDOWN` triple fault、`KVM_SYSTEM_EVENT_RESET`、ACPI/`0xcf9`/i8042) 或管控调用 `qmp_system_reset` (`qemu/hw/core/machine-qmp-cmds.c:365-368`) 时, 统一汇入 `qemu_system_reset_request(reason)` (`qemu/system/runstate.c:869-883`):
  - 若 `reboot_action == REBOOT_ACTION_SHUTDOWN` (且非内部 `SHUTDOWN_CAUSE_SUBSYSTEM_RESET`), **连 QMP `system_reset` 也会被一道转为 `shutdown_requested = reason`** (`871-873`);
  - 若是不可复位的机密计算 VM (`!cpus_are_resettable()` 且不支持 `rebuild_guest`), 报错并转为 `shutdown_requested` (`874-878`);
  - 否则写入 `reset_requested = reason`, 调 `cpu_stop_current()` 停下当前触发复位的 vCPU 并唤醒主循环 (`879-882`).

### 5.2 `qemu_system_reset` 原地硬复位流程与资源复用边界

主循环在 `main_loop_should_exit()` 中消费 `reset_requested` (`qemu/system/runstate.c:1045-1059`), 执行 `pause_all_vcpus() -> qemu_system_reset(request) -> resume_all_vcpus()`:

1. **先拉取最新寄存器 (`cpu_synchronize_all_states`, `qemu/system/runstate.c:679`)**: 防止设备/CPU 复位只重置部分字段时, 后续 `KVM_PUT_RESET_STATE` 把用户态过期的其余字段写回内核.
2. **常规 KVM VM 原地复用的 `Owner` 资源**:
   - **完全复用** `KVMState` (`/dev/kvm` fd 与 `vmfd`)、所有 vCPU 线程及 `cpu->kvm_fd` (含热拔后挂在 `kvm_parked_vcpus` 链表上的 vCPU fd, 复位时通过 `kvm_reset_parked_vcpus` 一并重置, `qemu/accel/kvm/kvm-all.c:557-564,3272-3274`)、`HostMemoryBackend` / `RAMBlock` 宿主机内存映射与 KVM memslots、所有 `BlockBackend` 磁盘 fd、`Chardev` 宿主连接及 TAP/vhost fd. (仅当机密计算 TDX/SEV 或显式开启 `new_accel_vmfd_on_reset` 时, 才走 `ac->rebuild_guest -> kvm_reset_vmfd` 关闭旧 `vmfd` 重建新 `vmfd` 并重绑 RAMBlock 与 vCPU, `qemu/system/runstate.c:689-711`, `qemu/accel/kvm/kvm-all.c:2800-2909`).
   - 若运行期发生过宿主机硬件内存 MCE 中毒页, `kvm_unpoison_all` 复位钩子会重新 `mmap` 替换中毒页以恢复干净物理内存 (`qemu/accel/kvm/kvm-all.c:1479-1488,3089`).
3. **三阶段设备树复位与重装引导镜像 (`mc->reset -> pc_machine_reset`, `qemu/hw/i386/pc.c:1653-1668`)**:
   - `qemu_devices_reset(RESET_TYPE_COLD)` 驱动根 `ResettableContainer` 执行三阶段协议 `enter` (切断对外新事务/中断输出) -> `hold` (重置设备内部状态、清空 PCI BAR/MSI-X/ioeventfd 动态路由、排空在途队列、通过 `rom_reset` 将内核/initrd/PVH/固件 ROM 重新拷贝回 Guest RAM, 重置 `kvm-pit`/`kvm-ioapic`/`kvm-i8259`/`kvm-apic`) -> `exit` (解除复位态恢复联动) (`qemu/hw/core/reset.c:173-177`, `qemu/hw/core/resettable.c:42-73`).
   - `pc_machine_reset` 在设备树复位完成后再对每个 vCPU 调 `x86_cpu_after_reset(cpu)` 以抵消设备复位期间可能误触发的 APIC 变动 (`qemu/hw/i386/pc.c:1660-1667`).
   - **`virtio-mem` 设备级复位 vs 系统级复位的精妙区分 (`qemu/hw/virtio/virtio-mem.c:1648-1655,1690-1734`)**: `VirtIOMEM` **故意不实现 `VirtioDeviceClass::reset` (`vdc->reset == NULL`)**, 因此 guest 驱动向 Virtio 状态寄存器写 0 触发设备级复位时, 只重置 virtqueue, 已热插内存块及其内容分毫不动 (严格遵守 Virtio 1.4 规范); 同时它单独向根系统复位容器注册了一个独立对象 `VirtioMemSystemReset`, 仅在整机系统级复位 (`RESET_TYPE_COLD`, 排除 `RESET_TYPE_WAKEUP`) 时调用 `virtio_mem_unplug_all(vmem)` 拔除块并回收内存!
4. **写回复位态寄存器并恢复/回退状态**: 调用 `cpu_synchronize_all_post_reset()` 将重置后的 x86 初始寄存器压入 KVM (`qemu/system/runstate.c:743`); 若此前处于 `RUNNING` 则 `resume_all_vcpus()` 继续运行, 若此前处于 `PAUSED`、`SHUTDOWN` (`-no-shutdown`)、`INTERNAL_ERROR`、`GUEST_PANICKED` 等非运行态, 则不启动 vCPU 而是将 `RunState` 退回 `RUN_STATE_PRELAUNCH` 等待管控发 `cont` (`qemu/system/runstate.c:1049-1058`).

---

## 6. Q8: 进程外壳、信号处理、QMP 退出收尾握手、`async-teardown` 与 Seccomp

1. **混合信号拓扑与重复信号语义 (`os-posix.c` & `util/main-loop.c`)**:
   - `os_setup_early_signal_handling()` 启动早期全局忽略 `SIGPIPE` (`qemu/os-posix.c:43-50`).
   - `qemu_signal_init()` 在主线程屏蔽 `SIG_IPI`、`SIGIO`、`SIGALRM`、`SIGBUS`、`SIGWINCH`; 其中 `SIG_IPI` 从 `signalfd` 集合中剔除 (仅允许目标 vCPU 线程接收), 其余四个转入非阻塞 `signalfd` 由主事件循环同步消费 (`qemu/util/main-loop.c:88-126`).
   - `SIGINT`、`SIGHUP`、`SIGTERM` **故意不走 `signalfd`** (注释说明是为了在 GDB 调试 QEMU 时仍能用 `^C` 中断进程, `qemu/util/main-loop.c:104-108`), 而是由 `os_setup_signal_handling()` 安装异步信号处理器 `termsig_handler -> qemu_system_killed(signo, pid)` (`qemu/os-posix.c:52-67`, 注意必须在 SDL/终端初始化之后安装以防被覆盖, `qemu/system/vl.c:2719-2720`).
   - **隐患与连续信号语义**: `qemu_system_killed()` 在异步信号上下文中直接调用了 `qemu_notify_event() -> qemu_bh_schedule()` (`qemu/system/runstate.c:951-963`), 且对连续多次 `SIGINT`/`SIGTERM` **仅有幂等语义而无升级语义**: 它能强行打破 `-no-shutdown` (`shutdown_action = SHUTDOWN_ACTION_POWEROFF; force_shutdown = true`), 但若进程随后卡死在 `qemu_cleanup()` 的 `pause_all_vcpus()` 或 `bdrv_flush_all()` 中, 后续再发多少次 `SIGTERM`/`SIGINT` 都不会再被消费, 只能靠外部发 `SIGKILL`.
2. **QMP `quit` 响应刷空收尾握手 (`monitor/monitor.c` & `qapi/qmp-dispatch.c`)**:
   - `qmp_quit()` **绝不直接调 `exit()`**, 仅置 `shutdown_action = POWEROFF` 并调用 `qemu_system_shutdown_request(SHUTDOWN_CAUSE_HOST_QMP_QUIT)` 后正常返回空字典 `{}` (`qemu/monitor/qmp-cmds.c:45-49`).
   - 主循环退出后进入 `qemu_cleanup()` -> `monitor_cleanup()` (`qemu/system/runstate.c:1178`, `qemu/monitor/monitor.c:573-627`):
     1. 置 `qmp_dispatcher_co_shutdown = true` 并唤醒分发协程, 通过 `AIO_WAIT_WHILE_UNLOCKED` **同时轮询 `qemu_aio_context` 与 `iohandler_ctx` 直至在途 QMP 命令协程 (含 `quit` 响应入队) 彻底退出** (`590-598`; `do_qmp_dispatch_bh` 专门调 `aio_wait_kick()` 防此处死等, `qemu/qapi/qmp-dispatch.c:134-143`).
     2. 停止 `mon_iothread` (`605-607`), 遍历所有 Monitor 显式调用 **`monitor_flush(mon)`** 将输出缓冲区中的 JSON 响应刷入内核 socket 后再销毁 Monitor 与 chardev (`610-621`), 保证客户端 100% 收到 `{"return": {}}` 后才看到 EOF.
   - **路径删除隐患**: `-pidfile` 注册了 `atexit` 钩子 `qemu_unlink_pidfile` (`qemu/system/vl.c:2701-2708`). 在 `cpr-exec` 模式下因原进程 `execvp` 不走 `exit()` 得以保留 pidfile, 但在双进程 `cpr-transfer` 热升级下源与目标绝不能共用同一 `-pidfile` 或自动 unlink 的监听 socket 路径, 否则源进程 `exit()` 时会误删新实例正在使用的路径.
3. **异步地址空间回收 (`async-teardown`, `qemu/system/async-teardown.c:29-108`)**:
   - 超大内存 VM 退出时内核在 `exit()` 中同步拆除海量页表可能耗时数十秒阻塞 libvirt. 开启 `-run-with async-teardown=on` 后, QEMU 在启动时用 `clone(..., CLONE_VM, ...)` 创建一个共享同一 `mm_struct` 但关闭了所有 fd (`qemu_close_all_open_fd`) 并设置 `PR_SET_PDEATHSIG(SIGHUP)` 的轻量级守护子进程 `cleanup/<pid>`. 主 QEMU 进程 `exit()` 时因 `mm_users` 引用计数未归零而瞬间退出, 随后 `cleanup/<pid>` 收到 `SIGHUP` 调 `_exit(0)`, 由其在后台承担内核释放超大内存页表的开销.
4. **Seccomp 安装模型 (`qemu/system/qemu-seccomp.c:118-435`)**:
   - QEMU 因历史包袱无法按线程角色做白名单隔离, 只能在 `qemu_process_early_options()` 极早期 (`qemu/system/vl.c:2615-2620`) 安装单一默认放行 (`SCMP_ACT_ALLOW`) + 黑名单 (`denylist`) 的全局过滤器, 并依赖 `SCMP_FLTATR_CTL_TSYNC` 同步到所有线程 (`303,322,351`). 这导致开启 `-sandbox on,spawn=deny` (封禁非线程 `clone`/`fork`/`execve`, `209-245`) 后会直接与 `-daemonize`、`async-teardown` 及 `cpr-exec` 热升级相冲突.

---

## 7. QEMU 痛点总结与对 Dragonball Evolved 架构的核心启示

| 维度 | QEMU 的设计痛点与竞态补丁 | 对本项目 (Typestate + 纯决策层) 的设计启示 |
| :--- | :--- | :--- |
| **Q1 状态与准入** | 16 个扁平 `RunState` 混杂所有权、运行态与故障原因; 非法转移直接 `abort()`; `-incoming` 期间 `stop`/`cont` 靠旁路全局变量 `autostart` 偷记意图; QMP 准入散落在各 handler 的 `if (runstate_check(...))` 中. | 坚持 `Vmm` (进程所有权层) + `Guest` (机器运行层) 嵌套建模; 将 "已构建待启动" 与 "冷恢复待唤醒" 统一为 `Owned { guest: Paused }` + 纯数据元数据 (验证 H1); 把 `(State, Operation) -> Admit / Reject` 收拢为单一零副作用纯函数表, 编译期与 `proptest` 双重穷尽, 绝不在 handler 中散落状态分支或运行时 `abort()`. |
| **Q2 静止与锁拓扑** | 单把全局 BQL 既保护控制面状态机又保护慢路径 MMIO; `pause_all_vcpus` 等 vCPU 时必须放开 BQL, 导致等待期间 `RunState` 可被并发篡改; vCPU 线程内调 `vm_stop` 无法同步生效只能带 `FIXME` 返回设备代码; `start_exclusive` 与 BQL、虚拟时钟 timer 与 `pause_all_vcpus` 存在多处死锁陷阱. | **确认 KVM 事实**: 慢路径 PIO/MMIO 处理后若被暂停打断, 确须带 `immediate_exit = 1` 重入一次 `KVM_RUN` (`-EINTR`) 以走完内核 `complete_userspace_io` (需在 `lifelab` L1 实测多段 MMIO / `REP` PIO!). 架构上绝不用大锁串行化控制面与数据面: 单线程 `vmm-main` 在 `Guest::Busy(Pausing)` 顶层事件循环中继续消费 `VcpuSlowExit` 通道直至收齐全部 vCPU 停靠回执与 Worker 按值归还的 `Core`, 从拓扑构造上消除持锁互等死锁. |
| **Q3 时钟与提取时机** | `vm_stop` 不提取寄存器而靠 `vcpu_dirty`、`vm_stopped`、`runstate_paused`、`clock_valid` 等分散可变布尔位惰性同步, 衍生出 `-incoming -S` 下未运行即查询/保存时覆盖迁入 PIT/clock 的潜伏 bug; `KVM_GET_MP_STATE` 隐式改写 `CS:RIP`; `MSR_IA32_TSCDEADLINE` 对 `KVM_SET_LAPIC` 和 `TSC` 有极脆弱的隐式时序依赖. | 1. **进入 `Paused` 即全量提取为不可变纯数据** (`FrozenKvmState`), 消除一切 `vcpu_dirty` / `vm_stopped` 惰性布尔位, 使快照导出与 `Handover` 序列化成为纯内存只读幂等操作; 2. 用 Typestate / 封装函数在类型上固化提取序 (`VCPU_EVENTS -> MP_STATE -> REGS/SREGS`) 与恢复序 (`IRQCHIP & LAPIC -> FEATURE_CONTROL/SREGS/TSC_KHZ/MSRS(TSC)/EVENTS/MP_STATE -> TSC_DEADLINE`), 并在 `Resume` 时统一执行 `KVM_SET_CLOCK` + `KVM_KVMCLOCK_CTRL` 与 `PIT2` 偏移平移. |
| **Q4 并发触发与合流** | 离散全局标量 `shutdown_requested`、`vmstop_requested` 直接赋值互相覆盖, 并发 panic / I/O 错误 / 信号丢失历史事实; 异步 `blk_error_action` 与 `cont` 竞态被迫在 `vm_prepare_start` 中伪造 `STOP`+`RESUME` 事件对. | 所有触发器作为事件进入单线程纯决策层 `step(state, event)`; 停机原因用满足交换律、结合律、幂等律的有限并半格 `ExitFacts` 汇聚, 任何并发故障与宿主信号只增不丢, `should_error_hold` 与 `derive_exit_code` 完全确定. |
| **Q5 移交提交与析构** | 共享同一套关闭路径, 靠运行时在 `BlockDriverState` 上打 `BDRV_O_INACTIVE` 可变标记防止源端 `qemu_cleanup` 误刷 qcow2 元数据, 靠故意不析构 QOM 设备树碰巧避免 VFIO exit 时误调 `UNMAP_DMA`; 正常停机无 `StoppingTimeout` 超时逃生, I/O 卡死即永久挂死. | 严格落实 **H3 与 L1/L4**: 所有 `Owner` 的 `Drop` 禁止刷盘、禁止重置共享硬件态、禁止 unlink 外部路径; 提供按值消耗 `Owned` 的两条互斥线性路径: (1) 本机 `Stopping` 显式刷盘并凭 `AllExited` ZST 证明门控 `HostMemory` `munmap` (若触发 `StoppingTimeout` 未拿齐证明则放弃 `munmap` 直接交由进程退出让内核回收 `mm_struct`, 借鉴 QEMU 不盲目 `munmap` 的安全边界同时补齐超时逃生); (2) `Handover` 提交后按值拆出移交 fd 并消耗 `Owned`, 从类型上剥夺源进程刷盘或重置后端的能力. |
| **Q6 复位与 Q8 外壳** | `-no-reboot` 甚至把宿主 QMP `system_reset` 一并变成关机; `virtio-mem` 必须拆出独立 `VirtioMemSystemReset` 才能区分设备复位与整机复位; 全局黑名单 seccomp 与 `spawn=deny` 阻塞 `exec`/`clone`; 信号处理器内非异步信号安全地调 BH, 且重复信号无法从卡死的刷盘阶段逃生. | 1. 清晰分离 guest 触发重启策略 (`RebootPolicy::Exit / Reset`) 与宿主显式 `ResetVm` API, 并在设备 trait 上显式区分 Virtio 传输级 reset 与整机级 reset; 2. 进程外壳通过 `signalfd` / Tokio 信号流在事件循环内安全处理多次信号单调升级 (如 `Graceful -> Stopping -> 强制超时退出`), 用线性 `ReplyToken` + UDS 刷空握手对标 `monitor_cleanup` 保证响应与 `SCM_RIGHTS` fd 100% 送达后再退出; 3. 坚持按线程角色 (`vmm-main`/`vcpu`/`worker`/`api`) 在线程本地初始化完成后各自安装最小白名单 seccomp BPF. |

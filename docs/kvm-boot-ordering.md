# Linux 6.18+ KVM SRCU 延迟机制与 VM 启动/恢复顺序

> 对应代码: `crates/vmm/src/kvm/vm.rs` (`NoIrqchip` -> `IrqchipReady` typestate).
>
> 参考内核版本: `.references/linux` (`v7.4-rc5`, 并核对 `v6.18` / `v7.0` 变更) 与 `.references/firecracker`.

## 1. 背景与直觉冲突

`crates/vmm/src/kvm/vm.rs` 用两个 typestate (`NoIrqchip` 和 `IrqchipReady`) 强制在注册初始 memslot 之后再创建内核态 IRQCHIP 与 PIT2. 注释指出: Linux 6.18 起, `kvm_io_bus_register_dev` 改为用 `call_srcu` 释放旧 bus, 紧接着做 memslot 更新 (`synchronize_srcu_expedited`) 即使在**没有任何读者**的情况下也会阻塞数个 jiffies.

这里容易产生一个直觉疑问: **冷启动或快照恢复阶段连 vCPU 都没有运行, `kvm->srcu` 上根本没有读者, 为什么同步等待还会卡住?**

结论是: **无 vCPU 运行时 `kvm->srcu` 上确实没有读者, 但阻塞的根因不在 "等读者退出", 而在于 Tree SRCU 的普通 grace period 会先把扫描 worker 挂在 jiffy timer 上休眠, 而后续的 `synchronize_srcu_expedited` 不会提前唤醒这个 timer.**

---

## 2. 零读者也会阻塞的内核根因

### 2.1 启动期确实没有活跃读者, 但普通 Tree SRCU 无同步快路径

- 核对 KVM 中全部 `srcu_read_lock(&kvm->srcu)` 调用点, 除 vCPU 路径外, 非 vCPU 读端仅出现在 MMU notifier (`linux/virt/kvm/kvm_main.c:592,891`)、NX hugepage 恢复 (`linux/arch/x86/kvm/mmu/mmu.c:8054`)、page_track、MSR filter、Xen 等路径. VM 初始化阶段无 vCPU 运行, `kvm->srcu` 上不存在活跃读者.
  - (`srcu_gp_start_if_needed()` 内部在 `linux/kernel/rcu/srcutree.c:1398-1478` 会短暂持有并释放 `__srcu_read_lock_nmisafe` 防止序号回绕, 返回前即释放, 不会阻塞后续 GP.)
- KVM 使用通用 `init_srcu_struct(&kvm->srcu)` (`linux/virt/kvm/kvm_main.c:1158`), 在 SMP 内核上底层为 Tree SRCU (`linux/kernel/rcu/srcutree.c`).
- 只有 Linux 7.x 新增的原子专用接口 `synchronize_srcu_atomic()` 才在调用线程内提供同步的零读者快路径 (`linux/kernel/rcu/srcutree.c:2195-2215`). 通用 Tree SRCU 的所有 grace period 推进与零读者检查 (`try_check_zero()`, `linux/kernel/rcu/srcutree.c:1221-1237`) 都由异步 workqueue 回调 `process_srcu()` 驱动 (`linux/kernel/rcu/srcutree.c:2026-2096,2320-2349`).

### 2.2 完整内核状态机链路

```mermaid
sequenceDiagram
    participant VMM as VMM 线程
    participant SRCU as "kvm->srcu (Tree SRCU)"
    participant Timer as "Timer Wheel / process_srcu"

    VMM->>SRCU: "KVM_CREATE_IRQCHIP / PIT2 / IOEVENTFD -> call_srcu(do_norm=true)"
    SRCU->>SRCU: "IDLE(X) -> SCAN1(X+1), needed=X+4, needed_exp 仍为 X"
    SRCU->>Timer: "srcu_get_delay()=1 -> queue_delayed_work(..., 1), expires=J0+1"
    Note over Timer: "process_srcu 挂在 timer 上休眠, 尚未扫描读者计数"

    VMM->>SRCU: "KVM_SET_USER_MEMORY_REGION -> synchronize_srcu_expedited(do_norm=false)"
    SRCU->>SRCU: "rcu_seq_snap(X+1)=X+8 (GP #2), 更新 needed_exp=X+8"
    Note over SRCU: "状态非 IDLE, 不调用 mod_delayed_work 提前唤醒"
    VMM->>VMM: "阻塞在 wait_for_completion()"

    Note over Timer: "等待 1-3 jiffies (calc_index +1 与 SMP/NO_HZ 跨 tick)"
    Timer->>SRCU: "timer 到期 -> 首次运行 process_srcu()"
    SRCU->>SRCU: "try_check_zero() 立刻确认 0 读者 -> GP #1 结束 (cbdelay=0)"
    SRCU->>SRCU: "srcu_reschedule(ssp, 0) 立刻完成 GP #2 (cbdelay=0)"
    SRCU-->>VMM: "wakeme_after_rcu 唤醒"
```

1. **Step 1: `kvm_io_bus_register_dev` 启动 normal GP 并挂上 1-jiffy timer**
   - Linux 6.18 合入 commit `7d9a0273c459` ("KVM: Avoid synchronize_srcu() in kvm_io_bus_register_dev()"), 将 `linux/virt/kvm/kvm_main.c:6136` 从 `synchronize_srcu_expedited(&kvm->srcu); kfree(bus);` 改为 `call_srcu(&kvm->srcu, &bus->rcu, __free_bus);`.
   - `call_srcu()` 传入 `do_norm = true` (`linux/kernel/rcu/srcutree.c:1648-1652`). 当 `kvm->srcu` 原本为 `SRCU_STATE_IDLE` (`srcu_gp_seq = X`) 时, `srcu_funnel_gp_start()` (`linux/kernel/rcu/srcutree.c:1180-1214`):
     - 将 `srcu_gp_seq_needed` 推进到 `X + 4`, 但因为 `do_norm == true`, **不更新 `srcu_gp_seq_needed_exp`** (保持 `X`);
     - 调用 `srcu_gp_start()` (`linux/kernel/rcu/srcutree.c:915-927`) 将 `srcu_gp_seq` 设为 `X + 1` (`SRCU_STATE_SCAN1`);
     - 调度 `&sup->work` (`process_srcu`): Linux 6.18 直接调用 `queue_delayed_work(rcu_gp_wq, &sup->work, !!srcu_get_delay(ssp))`; Linux 7.0+ (commit `7c405fb3279b`) 改为经 `irq_work_queue(&sup->irq_work)` -> `srcu_irq_work()` (`linux/kernel/rcu/srcutree.c:2351-2366`) 做同样调度.
   - 此时 `srcu_gp_is_expedited()` (`linux/kernel/rcu/srcutree.c:533-538`) 判断 `X + 1 < X` 为 **false**, 故 `srcu_get_delay()` (`linux/kernel/rcu/srcutree.c:730-753`) 返回 `SRCU_INTERVAL = 1` (`linux/kernel/rcu/srcutree.c:693`).
   - `__queue_delayed_work()` (`linux/kernel/workqueue.c:2715-2736`) 见 `delay != 0`, 不直接入队 workqueue, 而是设 `timer->expires = jiffies + 1` 并通过 `add_timer_global()` 挂入 timer wheel. 此时 `process_srcu` 从未运行, SRCU 尚未检测读端是否为 0.

2. **Step 2: 紧随其后的 `synchronize_srcu_expedited` 无法提前唤醒 timer**
   - `KVM_SET_USER_MEMORY_REGION` 经 `kvm_swap_active_memslots()` (`linux/virt/kvm/kvm_main.c:1660`) 调用 `synchronize_srcu_expedited(&kvm->srcu)` -> `__synchronize_srcu(ssp, false)` (`linux/kernel/rcu/srcutree.c:1658-1708`), 挂载 `wakeme_after_rcu` 后在 `wait_for_completion()` 休眠.
   - 因为 GP #1 已处于 `SRCU_STATE_SCAN1` (`X + 1`), `rcu_seq_snap()` (`linux/kernel/rcu/rcu.h:135-142`, 调用于 `linux/kernel/rcu/srcutree.c:1445`) 返回下一轮 GP #2 的序号 `s = X + 8`.
   - 随后无论进入 `srcu_funnel_gp_start()` (`linux/kernel/rcu/srcutree.c:1180-1214`) 还是 `srcu_funnel_exp_start()` (`linux/kernel/rcu/srcutree.c:1095-1120`), 都只会把 `srcu_gp_seq_needed_exp` 更新到 `X + 8`:
     - `srcu_funnel_gp_start()` 只在 `rcu_seq_state(sup->srcu_gp_seq) == SRCU_STATE_IDLE` (`linux/kernel/rcu/srcutree.c:1194`) 时才触发调度, 此刻状态是 `SRCU_STATE_SCAN1`;
     - `srcu_funnel_exp_start()` 更只改序号.
     - **两条路径都不会调用 `mod_delayed_work(rcu_gp_wq, &sup->work, 0)` 去取消或提前触发已在休眠的 `&sup->work` timer.**
   - 内核 `srcu_expedite_current()` 注释 (`linux/kernel/rcu/srcutree.c:1971-1973`, commit `34dc27f02cb3`) 也明确记载了该语义: *"If the current grace period is currently sleeping, that sleep will complete before expediting will take effect."*

3. **Step 3: Timer 到期后迅速排空**
   - timer 到期唤醒 `process_srcu()`, 首次调用 `try_check_zero()` 立刻确认 0 读者; 此时 `srcu_gp_is_expedited()` 已为 true, 故 `cbdelay = 0` (`linux/kernel/rcu/srcutree.c:1006-1007`), `srcu_gp_end()` 在 `linux/kernel/rcu/srcutree.c:1065-1075` 以 `srcu_reschedule(ssp, 0)` 立即启动并结束 GP #2, 随即执行 `wakeme_after_rcu` 唤醒调用方, `kvm->srcu` 回到 `SRCU_STATE_IDLE`.

4. **对比 (`NoIrqchip` 阶段, 无前置 `call_srcu`)**
   - `kvm->srcu` 处于 `SRCU_STATE_IDLE`. `synchronize_srcu_expedited` 先将 `srcu_gp_seq_needed_exp` 设为 `X + 4`, `srcu_get_delay()` 返回 `0`, `__queue_delayed_work(..., 0)` 走快路径直接 `__queue_work` 不经过 timer wheel, 全程约 `10-15 us`.

---

## 3. 为什么实际等待是 1-3 jiffies (而非 1 jiffy)

`SRCU_INTERVAL` 虽然定义为 `1`, 但真实墙钟等待落在 **`1-3` jiffies** (常见 `1-2` 或 `2-3` jiffies):

1. **Timer wheel 向上取整 (+1 tick -> `1-2` jiffies)**
   - `__queue_delayed_work` 设 `timer->expires = J0 + 1`.
   - 为避免在 tick 边缘提前触发, `calc_index()` (`linux/kernel/time/timer.c:525-540`) 在 level 0 无条件做 `expires = expires + 1`, 将 `bucket_expiry` 推到 **`J0 + 2`**.
   - 设挂 timer 时刻为 `J0 + f` (`0 <= f < 1`), 到 `J0 + 2` 的墙钟耗时为 `(2 - f)` jiffies, 即 **`1-2` jiffies**.
2. **SMP + `CONFIG_NO_HZ_COMMON` 跨 CPU `jiffies` 更新滞后 (再 +1 tick -> `2-3` jiffies)**
   - `queue_delayed_work` 使用 `WORK_CPU_UNBOUND` -> `add_timer_global()` (`linux/kernel/workqueue.c:2733`), 挂在 `BASE_GLOBAL` 上.
   - 在 SMP + `CONFIG_NO_HZ_COMMON` 下, 只有 `tick_do_timer_cpu` 负责调用 `tick_do_update_jiffies64()` 推进 `jiffies` (`linux/kernel/time/tick-sched.c:242-254`), 各 CPU tick 存在相位错开 (`sched_skew_tick`, `linux/kernel/time/tick-sched.c:1536-1541`), 且调用线程进入 `wait_for_completion()` 导致本核 idle 后, `BASE_GLOBAL` 定时器会经 `tmigr_cpu_deactivate()` 交由 timer migration 托管 (`linux/kernel/time/timer.c:2222-2225`).
   - 若负责检查到期的 CPU 在 `J0 + 2` 时刻运行 `run_local_timers()` (`linux/kernel/time/timer.c:2457`) 或 `tmigr_requires_handle_remote()` (`linux/kernel/time/timer_migration.c:1188-1233`) 早于 `tick_do_timer_cpu` 更新 `jiffies`, 它看到的 `jiffies` 仍为 `J0 + 1`, 于是错过本次 tick 并顺延到 **`J0 + 3`**, 耗时变为 `(3 - f)` jiffies, 即 **`2-3` jiffies**.

### 本机 `/dev/kvm` 实测对照

环境: `Linux 7.0.0-44-generic`, `CONFIG_HZ=1000`, `CONFIG_NO_HZ_FULL=y`, `CONFIG_TREE_SRCU=y`, 192 CPUs (Intel Xeon), 0 vCPU, 每次随机抖动 `0..1 ms` 打散 tick 相位:

| 场景 | 实测耗时分布 (`HZ=1000`) | 对应 jiffies |
| :--- | :--- | :--- |
| `set_memslot` 在 `irqchip` 之前 | `10.6 - 18.0 us` | 0 (无 timer) |
| 单个 `KVM_IOEVENTFD` -> `set_memslot` (绑 CPU 50) | `1.02 - 1.96 ms` (20/20 落在 `1-2 ms`) | `1-2` jiffies |
| 单个 `KVM_IOEVENTFD` -> `set_memslot` (绑 CPU 0 / 1) | `1.12 - 2.99 ms` | `1-3` jiffies |
| 单个 `KVM_IOEVENTFD` -> `set_memslot` (不绑核) | `2.05 - 2.98 ms` (25/25 落在 `2-3 ms`) | `2-3` jiffies |

> 备注: `crates/vmm/src/kvm/vm.rs:22` 中写的 `2-3 jiffies` 对应的是 SMP 常见上界; 更严格的区间是 `1-3 jiffies` (按 `CONFIG_HZ` 线性缩放, `HZ=1000` 为 `1-3 ms`, `HZ=250` 为 `4-12 ms`, `HZ=100` 为 `10-30 ms`).

---

## 4. 关键触发点与边界条件汇总

1. **会调用 `kvm_io_bus_register_dev` (`call_srcu(&kvm->srcu, ...)`) 的 ioctl**:
   - `KVM_CREATE_IRQCHIP`: PIC 3 次 (`linux/arch/x86/kvm/i8259.c:608-617`) + IOAPIC 1 次 (`linux/arch/x86/kvm/ioapic.c:734`).
   - `KVM_CREATE_PIT2`: 1~2 次 (`linux/arch/x86/kvm/i8254.c:774-781`, 含 `KVM_PIT_SPEAKER_DUMMY` 为 2 次).
   - `KVM_IOEVENTFD`: `linux/virt/kvm/eventfd.c:903`.
   - `KVM_REGISTER_COALESCED_MMIO`: `linux/virt/kvm/coalesced_mmio.c:142`.
2. **`KvmVm::create()` 内部为何不触发等待**:
   - `KVM_SET_IDENTITY_MAP_ADDR` 不改 io bus 也不改 memslot;
   - `KVM_SET_TSS_ADDR` 在 Intel VMX 下会注册 `TSS_PRIVATE_MEMSLOT` (`linux/arch/x86/kvm/vmx/vmx.c:5295`), 但此时 `kvm->srcu` 处于 `IDLE`, 走 `0-delay` 快路径.
3. **Intel VMX 与 AMD AVIC 的首个 vCPU 隐式 memslot**:
   - Intel VMX 在 `flexpriority_enabled && lapic_in_kernel(vcpu)` (`linux/arch/x86/kvm/vmx/vmx.c:769-772,7586-7590`)、AMD AVIC 在 `kvm_apicv_activated(vcpu->kvm)` (`linux/arch/x86/kvm/svm/avic.c:444-456`) 时, 创建第一个 vCPU 会调用 `kvm_alloc_apic_access_page()` (`linux/arch/x86/kvm/lapic.c:2910-2928`), 注册 `APIC_ACCESS_PAGE_PRIVATE_MEMSLOT` 并触发 `synchronize_srcu_expedited(&kvm->srcu)`.
   - 因为 x86 禁止在 `created_vcpus > 0` 后调用 `KVM_CREATE_IRQCHIP` (`linux/arch/x86/kvm/x86.c:4474-4476`), 若 `create_irqchip` 与 `create_vcpu(0)` 紧挨着执行, 这类主机必然在 `create_vcpu(0)` 付一次等待; 在二者之间插入耗时超过 `1-3 jiffies` 的非 KVM 工作即可完全掩盖.
4. **备选架构: `KVM_CAP_SPLIT_IRQCHIP`**:
   - 启用 `KVM_CAP_SPLIT_IRQCHIP` (`linux/arch/x86/kvm/x86.c:4007-4026`) 时 PIC/IOAPIC/PIT 位于用户态, 不调用 `kvm_io_bus_register_dev`, 零 `call_srcu`, 因此连 `create_vcpu(0)` 的那一次等待也不存在. 对追求亚毫秒级冷/温快照恢复且不依赖内核态 PIC/IOAPIC 的场景具有明显优势.
5. **`kvm->irq_srcu` (`KVM_SET_GSI_ROUTING` / `KVM_IRQFD`)**:
   - `kvm->irq_srcu` 在 KVM 中没有使用 `call_srcu`, 全部是 `synchronize_srcu_expedited(&kvm->irq_srcu)` (`linux/virt/kvm/irqchip.c:225`, `linux/virt/kvm/eventfd.c:113,131,454,582`), 不会卡 jiffy timer; 但仍应将初始路由表合并为单次 `KVM_SET_GSI_ROUTING` 调用以减少无效同步次数.

---

## 5. 冷启动与快照恢复的推荐初始化顺序 (x86_64 KVM)

三条约束共同决定最佳顺序:
1. **不交错 `kvm->srcu` 的 io bus 注册与 memslot 更新**, 并将非 KVM 耗时工作放到 `create_irqchip` 与 `create_vcpu(0)` 之间掩盖后台 GP;
2. **所有检查 `kvm->created_vcpus == 0` 的 VM 级 ioctl** (`linux/arch/x86/kvm/x86.c:4015-4705`) 在创建第一个 vCPU 前完成;
3. **快照恢复严格遵守 KVM 状态覆写依赖** (vCPU 内部序 -> 多核 TSC 对齐 -> VM clock/irqchip/pit2 -> 设备恢复/中断注入).

### Phase 1: 创建 VM 与 VM 级前期配置 (`NoIrqchip`)
- `KVM_CREATE_VM`
- `KVM_SET_IDENTITY_MAP_ADDR`、`KVM_SET_TSS_ADDR`
- VM 级能力: `KVM_CAP_DISABLE_QUIRKS2` (`KVM_X86_QUIRK_SLOT_ZAP_ALL`)、`KVM_CAP_X86_DISABLE_EXITS`、`KVM_SET_BOOT_CPU_ID` 等
- **快照恢复特有**: 若快照带 `tsc_khz` 且主机支持 TSC scaling, 可直接对 VM fd 调用 `KVM_SET_TSC_KHZ` (`linux/arch/x86/kvm/x86.c:4691-4711`) 设置 `default_tsc_khz`, 后续创建的 vCPU 自动继承.

### Phase 2: 一次性准备并注册全部初始 memslot (仍在 `NoIrqchip`)
- **冷启动**: `mmap` / `memfd` 分配并映射全部 guest RAM、PMEM/DAX、ROM、virtio-mem 区域.
- **快照恢复**: 映射快照内存后端 (文件 `mmap` / `memfd` / 匿名内存 + UFFD 绑定; 需要 diff snapshot 时设置 `KVM_MEM_LOG_DIRTY_PAGES`).
- **集中调用 `KVM_SET_USER_MEMORY_REGION`** 注册全部初始 memslot (`kvm->srcu` 为 `IDLE`, 无 jiffy 等待).

### Phase 3: 创建内核态中断控制器 (`NoIrqchip` -> `IrqchipReady`)
- 调用 `KVM_CREATE_IRQCHIP` + `KVM_CREATE_PIT2` (启动后台 `1-3 jiffies` normal GP).
- (若采用 `KVM_CAP_SPLIT_IRQCHIP` 则无后台 GP.)

### Phase 4: 插入非 KVM / 非 memslot 重工作 (掩盖 Phase 3 后台 GP)
- **冷启动**: 加载 kernel 镜像与 initrd 到 guest RAM, 写入 `boot_params` / cmdline / e820 / MP / ACPI 表; 打开磁盘/TAP/vhost/socket 宿主机后端、初始化用户态设备对象 (先不调 `KVM_IOEVENTFD`). 加载内核镜像通常已超过 `1-3 ms`, 到 Phase 5 时后台 GP 已自然完成.
- **快照恢复**: 打开宿主机磁盘/网络/vsock 后端、展开/构造用户态设备对象、启动 UFFD page-fault 处理线程. 尽量把非 KVM I/O 和反序列化放在这里与后台 GP 重叠.
  - 注: Firecracker 当前在 `create_vcpus()` 入口才调 `setup_irqchip()` (`firecracker/src/vmm/src/arch/x86_64/vm.rs:117-120`, `firecracker/src/vmm/src/builder.rs:249-265`), 两者间无缓冲工作, 因此 Intel/AVIC 主机每次都会在 `vcpu(0)` 硬付该等待; 拆开后可将其大部分或全部隐藏.

### Phase 5: 创建全部 vCPU (`KVM_CREATE_VCPU(0..N)`)
- Intel VMX / AMD AVIC 仅在 `vcpu(0)` 注册私有 `APIC_ACCESS_PAGE_PRIVATE_MEMSLOT`. 若 Phase 4 已超过后台 GP 时间, 此步耗时降回 ~10-30 us; 后续 `vcpu(1..N)` 不改 memslot.

### Phase 6: 配置 / 恢复 vCPU 状态与内核态 VM 状态
- **冷启动**: 为各 vCPU 设置 `KVM_SET_CPUID2`、初始 `SREGS`/`REGS`/`FPU`/`MSRS`/`LAPIC`/`MP_STATE`.
- **快照恢复** (必须在任意 vCPU 进入 `KVM_RUN` 前完成, 参考 `firecracker/src/vmm/src/arch/x86_64/vcpu.rs:740-805` 与 `firecracker/src/vmm/src/builder.rs:600-649`):
  1. **单 vCPU 内部严格顺序**:
     1. `KVM_SET_CPUID2` (决定后续特性/MSR/XSAVE 合法性, 最先);
     2. `KVM_SET_MP_STATE`;
     3. `KVM_SET_REGS` (会无条件清 pending exceptions, 必须在 `SET_VCPU_EVENTS` 之前);
     4. `KVM_SET_SREGS` (恢复 `APIC_BASE` MSR 且影响 pending interrupt, 必须在 `SET_LAPIC` 和 `SET_VCPU_EVENTS` 之前);
     5. `KVM_SET_XSAVE` / `KVM_SET_XCRS` / `KVM_SET_DEBUGREGS`;
     6. `KVM_SET_LAPIC` (必须在 `SET_SREGS` 之后、`SET_MSRS` 之前, 因为 `IA32_TSC_DEADLINE` MSR 依赖已就绪的 LAPIC);
     7. `KVM_SET_MSRS`;
     8. `KVM_SET_VCPU_EVENTS` (必须在 `SET_REGS` / `SET_SREGS` 之后, 且所有其他 vCPU 均未运行);
     9. `KVM_KVMCLOCK_CTRL` (可选, 通知 guest 经历过暂停避免 softlockup 误报).
  2. **多 vCPU TSC offset 对齐**: 逐核写 `MSR_IA32_TSC` 会导致各 vCPU 的 TSC offset 存在偏差, 在恢复 VM clock 前统一对齐 (如通过 `KVM_VCPU_TSC_OFFSET`).
  3. **内核态 VM 状态**: `KVM_SET_PIT2` -> `KVM_SET_CLOCK` (在 TSC 对齐之后) -> `KVM_SET_IRQCHIP` (PIC master / PIC slave / IOAPIC).

### Phase 7: 批量路由、绑定事件 fd 与进入 `KVM_RUN`
- 将全部设备的 GSI 路由合并为**单次 `KVM_SET_GSI_ROUTING`**.
- 注册所有设备的 `KVM_IRQFD` 和 **`KVM_IOEVENTFD`**: 此时所有 memslot 均已注册完毕, `KVM_IOEVENTFD` 触发的 `call_srcu(&kvm->srcu, ...)` 在后台异步释放旧 bus, 对启动路径零阻塞.
- **快照恢复特有**: 任何在恢复时需要主动向 guest 注入中断的设备 (例如 VMGenID 通知新 generation ID) 必须安排在 `KVM_SET_IRQCHIP` + `KVM_SET_GSI_ROUTING` + `KVM_IRQFD` **之后**, 防止注入的中断被 `KVM_SET_IRQCHIP` 覆盖.
- 启动设备 I/O 线程 / 确认 UFFD handler 就绪, 拉起 vCPU 线程进入 `KVM_RUN`.

---

## 6. 参考源码索引

- Linux KVM:
  - `linux/virt/kvm/kvm_main.c:592,891,1158,1660,6136`
  - `linux/virt/kvm/eventfd.c:113,131,454,582,903`
  - `linux/virt/kvm/irqchip.c:225`
  - `linux/virt/kvm/coalesced_mmio.c:142`
  - `linux/arch/x86/kvm/i8259.c:608-617`, `linux/arch/x86/kvm/ioapic.c:734`, `linux/arch/x86/kvm/i8254.c:774-781`
  - `linux/arch/x86/kvm/x86.c:4007-4026,4357-4392,4474-4476,4691-4711`
  - `linux/arch/x86/kvm/vmx/vmx.c:769-772,5295,7586-7590`, `linux/arch/x86/kvm/svm/avic.c:444-456`, `linux/arch/x86/kvm/lapic.c:2910-2928`
- Linux SRCU / Workqueue / Timer:
  - `linux/kernel/rcu/srcutree.c:533-538,693,730-753,915-927,1006-1007,1065-1075,1095-1120,1180-1214,1221-1237,1398-1478,1648-1708,1971-1973,2026-2096,2195-2215,2320-2366`
  - `linux/kernel/rcu/rcu.h:135-142`
  - `linux/kernel/workqueue.c:2699-2737`
  - `linux/kernel/time/timer.c:525-540,2222-2225,2457-2461`
  - `linux/kernel/time/timer_migration.c:1188-1233`
  - `linux/kernel/time/tick-sched.c:242-254,1536-1541`
- Firecracker:
  - `firecracker/src/vmm/src/builder.rs:249-265,572-669`
  - `firecracker/src/vmm/src/arch/x86_64/vm.rs:117-179`
  - `firecracker/src/vmm/src/arch/x86_64/vcpu.rs:740-806`

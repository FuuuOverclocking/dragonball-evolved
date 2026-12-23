# x86 时钟与内核定时器虚拟化专题调研

> 状态: 专题研究报告 (2026-12-14). 主机实测环境: Linux `7.0.0-44-generic` (Intel Xeon 6982P-C, 192 CPUs, `kvm_intel.preemption_timer=Y`, `kvm_intel.enable_apicv=Y`).
> 参考源码基线 (`.references/`): `linux` (`d06ce6f1eb5e`, `v7.4-rc5`), `qemu` (`e138ee8ccd`), `cloud-hypervisor` (`4ba01039f`), `firecracker` (`965ce68f7`), `crosvm` (`9596d8cb7`).
> 关联文档: `docs/drafts/lifecycle-survey.md` (Q3、B12、§3.2), `docs/drafts/lifecycle-survey/linux-kvm.md` (§2、§3.4), `docs/drafts/lifecycle-concurrency.md` (§4.1、§4.2), `docs/drafts/snapshot.md`, `docs/kvm-boot-ordering.md`.
> 证据标注约定: 全文严格区分 **源码确认** (直接核验参考源码行号)、**实测确认** (本机 `/dev/kvm` 探针 `crates/vmm/src/kvm/clock_tests.rs` 实证)、**推断** (基于前述事实推导的边界与建议).

---

## 实现与本文的差异 (2026-12-22)

原地暂停与恢复已实现 (`crates/vmm/src/kvm/clock.rs`), 语义是本文推荐的冻结虚拟时间. 实测 guest 每 5 ms 读一次时钟: 暂停 1 s, 原来各时钟都跳 1004 ms, 现在最大一步是 5 ms. 实现比 §0.1 的方案简单, 不同之处如下:

| 本文 | 实现 | 原因 |
| :--- | :--- | :--- |
| 恢复时先让全部 vCPU 平移 TSC, 再 `KVM_SET_CLOCK` | `vmm-main` 先 `KVM_SET_CLOCK`, 再放行; 每个 vCPU 在进入 guest 之前平移自己的 TSC | `vmm-main` 不能等待 vCPU (C1). 代价是 vCPU 陆续恢复的瞬间, KVM 会短暂退出 master clock, 最后一个 vCPU 平移后自动恢复, kvmclock 的值不受影响 |
| 平移量取 vCPU 0 的 guest TSC 之差 | 取 `vmm-main` 读到的宿主 TSC 之差, 并累计各次暂停 | 同样是为了不等待 vCPU. 前提是没有 TSC scaling, 即从不调用 `KVM_SET_TSC_KHZ`. 用累计值, 是因为 vCPU 可能没来得及响应一次恢复就又被要求停靠 |
| 停靠时用 `KVM_SET_LAPIC` 停掉 one-shot 与 periodic 定时器 | 不停, 只处理 TSC deadline | `KVM_SET_LAPIC` 写回整个 LAPIC. vCPU 停靠时 Worker 可能还在发中断, 读出与写回之间到达的中断会丢失. 不停的后果只是定时器最多提前一个暂停时长触发, 而 Linux 只有在被要求不用 deadline 时才用这两种模式 |
| 恢复时调用 `KVM_KVMCLOCK_CTRL` | 不调用 | 它用来告诉 guest 时间跳过了一段, 冻结之后没有跳变. 做 `AdvanceRealtime` 时需要 |
| PIT 为 `mode = 0` 时按特征判断是否恢复 (C-D3 (a)) | 停表前在走就原样恢复 | 我们的 FADT 声明了 `HW_REDUCED_ACPI`, Linux 不碰 PIT; 其他 guest 最多多收一次 IRQ 0 |

C-D1 按 (b) 实现, 但只针对 TSC deadline; C-D2 按 (a); C-D4 属于冷恢复, 尚未实现.

## 0. 摘要

### 0.1 推荐方案总览

1. **原地 `Pause -> Resume` 冻结虚拟时间 (问题 1)**:
   - **Stage 2 (全核与全 Worker 停妥后) 严格顺序**:
     1. **先停内核 `PIT2`**: `vmm-main` 调 `KVM_GET_PIT2` 保存 `pit_state`, 若 `channels[0].mode != 0xff` 则写入 `channels[0].mode = 0xff` 调用 `KVM_SET_PIT2` 取消宿主机 `hrtimer` 并同步排空 `kvm-pit/<pid>` 线程 (防止后续采 LAPIC/IRQCHIP 时被后台注入最后一拍 IRQ 0);
     2. **各已停靠 vCPU 在自己线程采集本地时间锚点并停掉活跃 LAPIC 定时器**:
        - 读 `KVM_GET_DEVICE_ATTR(KVM_VCPU_TSC_CTRL, KVM_VCPU_TSC_OFFSET)` 得 `tsc_offset`;
        - 单次 `KVM_GET_MSRS` 同时读 `MSR_IA32_TSC` (`guest_tsc`) 与 `MSR_IA32_TSC_DEADLINE` (`tsc_deadline`);
        - 调 `KVM_GET_LAPIC` 保存 4 个定时器寄存器 (`APIC_LVTT`、`APIC_TMICT`、`APIC_TMCCT`、`APIC_TDCR`), 并视模式就地停表 (`TSC-deadline` 且 `tsc_deadline != 0` 时写 `MSR_IA32_TSC_DEADLINE = 0`; `Periodic` 或活跃 `One-shot` (`TMICT > 0 && TMCCT > 0`) 时写副本 `APIC_TMICT = 0` 调 `KVM_SET_LAPIC`);
     3. **`vmm-main` 调 `KVM_GET_CLOCK`** 采集 VM 级 `clock_anchor` (`clock`、`flags`、`realtime`、`host_tsc`).
   - **原地 `Resume` 严格顺序 (唤醒 Worker 与 vCPU 进入 `KVM_RUN` 之前)**:
     1. **计算单 VM 统一平移量**: 在 vCPU 0 线程重读一次 `MSR_IA32_TSC`, 计算 `delta_tsc = tsc0_now.wrapping_sub(anchor.vcpu0_guest_tsc)` (内核自动按 `l1_tsc_scaling_ratio` 缩放, 同时兼容 1:1 TSC、TSC scaling 与非 master clock);
     2. **全核同步平移 `TSC_OFFSET`**: 各核在自己线程写入 `KVM_SET_DEVICE_ATTR(KVM_VCPU_TSC_OFFSET, old_offset[i].wrapping_sub(delta_tsc))`;
     3. **冻结回写 `kvmclock`**: `vmm-main` 调 `KVM_SET_CLOCK` (`clock = anchor.clock`, **清除 `KVM_CLOCK_REALTIME` 位**即 `flags = 0`), 当场保持/恢复 `use_master_clock` 与 `KVM_CLOCK_TSC_STABLE`;
     4. **通知暂停标记**: 全核调用 `KVM_KVMCLOCK_CTRL` (将 `-EINVAL` 视为合法无操作忽略);
     5. **重武装 LAPIC 定时器**: `TSC-deadline` 且 `tsc_deadline != 0` 时写 `MSR_IA32_TSC_DEADLINE = anchor.tsc_deadline`; `Periodic` 或活跃 `One-shot` (`TMICT > 0 && TMCCT > 0`) 时将当前 `KVM_GET_LAPIC` 叠回保存的 4 个定时器寄存器并调 `KVM_SET_LAPIC`; `One-shot` 且 `TMICT > 0 && TMCCT == 0` 时**不调 `KVM_SET_LAPIC`** 以避免虚假中断;
     6. **恢复 `PIT2`**: 按模式决定是否回写 `saved_pit` (若 `mode == 0xff` 或命中 Linux 禁用特征 `mode == 0 && count == 0x10000` 且 PIC/IOAPIC IRQ 0 均屏蔽, 保持 `mode = 0xff` 消除虚假中断; 否则回写 `saved_pit`).
2. **延迟提取 (`Paused<Live> -> Paused<Frozen>`) 结论 (问题 2、4)**:
   - **[源码确认 + 实测确认]** 纠正此前草案误判: 内核 LAPIC 定时器在停靠期到期**绝不改写 `APIC_IRR`**, 只置 `pending = 1` / `expired_tscdeadline` / `KVM_REQ_UNBLOCK`. 但 `One-shot` 与 `Periodic` 模式的 `APIC_TMCCT` 按 `target_expiration - ktime_get()` 实时计算, 若 Stage 2 不采集, 延迟提取时 `TMCCT` 已衰减归零或相位漂移, 必然破坏快照正确性.
   - **[源码确认 + 推断]** 按上述方案将 `MSR_IA32_TSC_DEADLINE` 与 `KVM_GET_LAPIC` 定时器 4 寄存器纳入 Stage 2 时间锚点并停表后, **延迟提取 `Paused<Live> -> Paused<Frozen>` 完全成立**: 导出时照常提取 `MP_STATE -> REGS -> SREGS -> XSAVE2 -> XCRS -> DEBUGREGS -> LAPIC -> CPUID2 -> MSRS -> VCPU_EVENTS` 与 `IRQCHIP`, 但用 Stage 2 锚点中的 `clock`、`pit2`、`tsc_deadline`、`guest_tsc`/`tsc_offset` 以及 `lapic` 定时器 4 寄存器覆盖实时读值 (保留导出时刻的 `IRR`/`ISR`/`TMR` 以与 `IOAPIC` 保持一致), 最后再采 KVM 脏页位图.
3. **冷快照恢复与原地暂停统一 (问题 5)**:
   - 原地 `Pause -> Resume` 严格等价于 "`Freeze` 模式 + 同机复用 `VmFd`/`VcpuFd`". 冷恢复继续坚持 `docs/drafts/lifecycle-survey.md` §3.2 第 1 条的**两轮写 MSR 序列**, 使 `Freeze` 与 `AdvanceRealtime` 共享同一套骨架, 仅在跨核 `KVM_VCPU_TSC_OFFSET` 对齐步和 `KVM_SET_CLOCK` 的 `KVM_CLOCK_REALTIME` 标志上分流.
4. **PVH Linux guest 与 PIT2 (问题 3)**:
   - **[源码确认]** 现代 x86_64 PVH 直启 Linux guest 在 CPUID 暴露 `KVM_FEATURE_CLOCKSOURCE2` + `X86_FEATURE_ARAT` + `X86_FEATURE_TSC_DEADLINE_TIMER` 时, 运行期**完全不使用 PIT** (既不作 clocksource 也不作 clockevent 与校准源). 若 ACPI FADT 进一步设置 `ACPI_FADT_HW_REDUCED`, Linux 甚至连初始化阶段的 `clockevent_i8253_disable()` 都不执行, `PIT2` 终生停在 `mode = 0xff`.

### 0.2 需要用户拍板的决策项

| 编号 | 决策项 | 选项对比 | 推荐 |
| :--- | :--- | :--- | :--- |
| C-D1 | **Stage 2 是否立即停掉活跃 LAPIC 定时器** | (a) Stage 2 仅采集锚点不停 LAPIC, 等 Resume 覆盖; (b) Stage 2 采集并停掉活跃 LAPIC (`TSC_DEADLINE = 0` 或 `TMICT = 0`), Resume 恢复 | **推荐 (b)**: 长暂停期间零宿主机 `hrtimer` 周期唤醒, 消除 `expired_tscdeadline` 残留与跨核 `vcpu_load` 提前结算风险, 仅增加 1 次条件 ioctl |
| C-D2 | **D3(a) 完整状态提取时机最终拍板** | (a) 保留延迟提取 `Paused<Live> -> Paused<Frozen>`, Stage 2 采最小锚点 (每核 3 次只读 + 最多 1 次停表); (b) Stage 2 直接一次性全量提取 `FrozenKvmState` | **推荐 (a)** (若重视纯 `Pause -> Resume` 低延迟, 尤其大 vCPU 数免去每核 `XSAVE2` + 100+ MSRs 拷贝), 锚点修补后已无正确性漏洞; 若目标机 vCPU 较少且更看重零叠加逻辑简洁性, 选 (b) 亦可 |
| C-D3 | **PIT2 `mode = 0` 恢复时的虚假中断修正策略** | (a) 当 `mode == 0 && count == 0x10000` 且 PIC `imr & 1 != 0` 与 IOAPIC pin 0/2 均 masked 时保持 `mode = 0xff`, 否则恢复原值; (b) 无条件恢复 `saved_pit` 接受一次被屏蔽的边沿 | **推荐 (a)**: 精准匹配 Linux `clockevent_i8253_disable()`, 消除虚假 IRQ 0 且对罕见活跃 one-shot 保持活性; 同时建议 PVH ACPI FADT 启用 `HW_REDUCED_ACPI` 从根源跳过 PIT |
| C-D4 | **冷恢复 `Freeze` 模式下 `MSR_KVM_WALL_CLOCK*` 策略** | (a) 在 `KVM_SET_CLOCK(flags=0)` 后正常写入非零 `MSR_KVM_WALL_CLOCK*` (使 `wall_clock + kvmclock == host_realtime`); (b) `Freeze` 下跳过写 `MSR_KVM_WALL_CLOCK*` 以完全冻结客体内存旧值 | **推荐 (a)**: 与 `AdvanceRealtime` 恢复路径统一, 彻底杜绝逆序快出整段 `T_uptime` 的严重 Bug, 且 Linux 正常读取 `CLOCK_REALTIME` 走软件 timekeeping 不会因写该 MSR 突然跳变 |

---

## 1. 问题 1: 冻结虚拟时间的精确 ioctl 序列

### 1.1 暂停时采集什么

- **[源码确认]** `KVM_GET_CLOCK` (`linux/arch/x86/kvm/x86.c:1676-1733, 4346-4355`, `linux/Documentation/virt/kvm/api.rst:1060-1097`) 返回 `struct kvm_clock_data`:
  - `clock`: 当前 VM 统一的 `kvmclock` 纳秒值;
  - 当 `ka->use_master_clock == true` 时, `__get_kvmclock_master_clock` (`x86.c:1687-1692`) 通过同一次宿主机 `ktime_get_snapshot_id(CLOCK_REALTIME, &snap)` (`x86.c:1506-1517`) 原子采集并置位三标志:
    - `KVM_CLOCK_TSC_STABLE` (`0x2`): `clock` 是此刻由宿主机 TSC 与 `master_tsc_mul`/`master_tsc_shift` 精确推导的稳定值;
    - `KVM_CLOCK_REALTIME` (`0x4`): `realtime` 填入同一瞬间的宿主机 `CLOCK_REALTIME` 纳秒值;
    - `KVM_CLOCK_HOST_TSC` (`0x8`): `host_tsc` 填入同一瞬间的宿主机物理 `RDTSC`.
  - 当 `ka->use_master_clock == false` 时, `flags == 0`, `realtime == 0`, `host_tsc == 0`, `clock = get_kvmclock_base_ns() + ka->kvmclock_offset` (`x86.c:1727-1731`).
- **[源码确认]** 各 vCPU 的 TSC 状态如何在自己线程采集:
  1. `KVM_GET_DEVICE_ATTR(group = KVM_VCPU_TSC_CTRL, attr = KVM_VCPU_TSC_OFFSET)` (`x86.c:3286-3304`): 直接读出 `vcpu->arch.l1_tsc_offset` (`u64`), 零启发式副作用.
  2. `KVM_GET_MSRS([MSR_IA32_TSC, MSR_IA32_TSC_DEADLINE])` (`linux/arch/x86/kvm/msrs.c:1968-1988, 2021`): 对 `host_initiated` 读返回 `kvm_scale_tsc(rdtsc(), vcpu->arch.l1_tsc_scaling_ratio) + vcpu->arch.l1_tsc_offset` (即当前 guest 视角的 L1 TSC), 同时在同一次 ioctl 顺带取出 `MSR_IA32_TSC_DEADLINE`.
  3. 仅需在冷快照导出或 TSC scaling 判定时额外调用 `KVM_GET_TSC_KHZ` (`x86.c:3712-3718`), 或在 vCPU 创建期缓存.
- **[源码确认 + 推断]** **为何计算暂停期 `delta_tsc` 应使用 vCPU 0 的 `MSR_IA32_TSC` 差值, 而不是直接拿 `KVM_GET_CLOCK.host_tsc` 相减**:
  - `x86.c:1179-1183, 3329` 表明 L1 客体 TSC 公式为:
    ```text
    guest_tsc(t) = kvm_scale_tsc(host_tsc(t), l1_tsc_scaling_ratio) + l1_tsc_offset
    ```
  - 虽 `linux/Documentation/virt/kvm/devices/vcpu.rst:257` 简写为 `guest_tsc = host_tsc + offset`, 但实际内核 `l1_tsc_offset` 的单位是**缩放后的客体 TSC 周期** (`x86.c:1174-1176, 3329`)! 若该 VM 曾从异频宿主机迁入并启用了硬件 TSC scaling (例如宿主 3.0 GHz、客体 2.0 GHz), 直接减去未缩放的 `host_tsc_resume - host_tsc_pause` 会多扣 50% 周期, 导致客体 `RDTSC` 严重倒退!
  - 此外当 `use_master_clock == false` 时 `KVM_GET_CLOCK.host_tsc == 0` 不可用.
  - 相反, 在暂停与恢复时刻均在参考核 vCPU 0 读取 `MSR_IA32_TSC`:
    ```text
    delta_tsc = guest_tsc_vcpu0(T_resume).wrapping_sub(guest_tsc_vcpu0(T_pause))
              = kvm_scale_tsc(host_tsc(T_resume), ratio) - kvm_scale_tsc(host_tsc(T_pause), ratio)
    ```
    由内核按精确硬件缩放比计算, 在 1:1 TSC、硬件 TSC scaling 与非 master clock 三种情况下均严格精确且不倒退.

### 1.2 恢复时的精确 ioctl 序列

在全部 vCPU 仍处于 `Parked`、尚未重新进入 `KVM_RUN` 时执行:

1. **vCPU 0 本地线程**: 读 `tsc0_now = KVM_GET_MSRS(MSR_IA32_TSC)`, 计算全 VM 共享的单一平移量 `delta_tsc = tsc0_now.wrapping_sub(anchor.vcpu0_guest_tsc)`.
2. **全部 vCPU (0..N-1) 各自本地线程**: 写 `KVM_SET_DEVICE_ATTR(KVM_VCPU_TSC_CTRL, KVM_VCPU_TSC_OFFSET)` = `anchor.vcpu[i].tsc_offset.wrapping_sub(delta_tsc)`.
3. **`vmm-main`**: 调用 `KVM_SET_CLOCK`, 传入 `kvm_clock_data { clock: anchor.clock.clock, flags: 0, realtime: 0, host_tsc: 0, .. }` (关键: **必须清除 `KVM_CLOCK_REALTIME` 位**; 内核在 `x86.c:4367-4371` 允许但忽略 `TSC_STABLE` 与 `HOST_TSC`, 仅消费 `KVM_CLOCK_REALTIME`, `x86.c:4384-4392`).
4. **全部 vCPU (0..N-1) 各自本地线程**: 调用 `KVM_KVMCLOCK_CTRL` (`x86.c:3261-3268`). 若返回 `-EINVAL` (guest 尚未激活 `MSR_KVM_SYSTEM_TIME*`, 如早期引导或 `no-kvmclock`), 必须视为合法无操作忽略 (**实测确认**).
5. **全部 vCPU (0..N-1) 各自本地线程**: 按第 2 节规则重武装 LAPIC 定时器 (`MSR_IA32_TSC_DEADLINE` 或 `KVM_SET_LAPIC`).
6. **`vmm-main`**: 按第 3 节规则恢复 `PIT2` (`KVM_SET_PIT2`).
7. 激活设备 Worker -> 放行全部 vCPU 进入 `KVM_RUN`.

### 1.3 四个核心子问题深度解析

#### (1) 多 vCPU 如何保持一致

- **[源码确认]** `kvm_arch_tsc_set_attr` (`x86.c:3314-3336`) 持 VM 级自旋锁 `kvm->arch.tsc_write_lock` 执行:
  ```c
  matched = (vcpu->arch.virtual_tsc_khz &&
             kvm->arch.last_tsc_khz == vcpu->arch.virtual_tsc_khz &&
             kvm->arch.last_tsc_offset == offset);
  ...
  __kvm_synchronize_tsc(vcpu, offset, tsc, ns, matched, true);
  ```
- **[源码确认]** 所有 vCPU 减去**同一个 `delta_tsc`**:
  - 若暂停前各核拥有相同 `l1_tsc_offset = O_old` (所有正常开启 master clock 的 SMP Linux guest), 则全部 vCPU 获得**逐位相等**的 `O_new = O_old.wrapping_sub(delta_tsc)`. 无论哪个核先抢到 `tsc_write_lock`, 第 1 个核开启新代 (`cur_tsc_generation++`, `nr_vcpus_matched_tsc = 0`, `last_tsc_offset = O_new`, `x86.c:1356-1360`), 其余 `N - 1` 个核全部命中 `matched == true` 并递增 `nr_vcpus_matched_tsc` (`x86.c:1361-1363`), 最终严格满足 `nr_vcpus_matched_tsc + 1 == online_vcpus`.
  - 若暂停前 guest 曾主动改写某核 `MSR_IA32_TSC_ADJUST` 造成核间有意偏斜 (`O_i != O_j`), 减同一 `delta_tsc` 精确保留原有相对偏斜 `O_i - O_j`, 且绝不篡改 `vcpu->arch.ia32_tsc_adjust_msr` (`msrs.c:1596-1606, 1641-1648` 仅在 guest 写 MSR 时更新 `ia32_tsc_adjust_msr`).
  - **为什么不用 `KVM_SET_MSRS(MSR_IA32_TSC)` 做暂停恢复**: `KVM_SET_MSRS(MSR_IA32_TSC)` 走 `kvm_synchronize_tsc` (`x86.c:1373-1439`), 依赖历史遗留的 **1 秒 slop 启发式** (`x86.c:1399-1415`), 不仅在写入间隔偶发超 1 秒或 `user_set_tsc == false` 时破坏多核匹配, 而且会按各核写入瞬间的 `rdtsc()` 重新算偏移, 缺乏确定性.

#### (2) 与 master clock 及 `KVM_CLOCK_TSC_STABLE` 的关系

- **[源码确认]** `pvclock_update_vm_gtod_copy` (`x86.c:1563-1614`) 决定 `ka->use_master_clock` 的 4 个充要条件:
  1. `host_tsc_clocksource`: 宿主机使用 TSC clocksource (`CSID_X86_TSC`, `x86.c:1453-1461`);
  2. `vcpus_matched`: `ka->nr_vcpus_matched_tsc + 1 == atomic_read(&kvm->online_vcpus)` (`x86.c:1571-1572`);
  3. `!ka->backwards_tsc_observed`: 未发生宿主机 S3/S4 导致物理 TSC 倒退 (`x86.c:1583, 9866`);
  4. `!ka->boot_vcpu_runs_old_kvmclock`: vCPU 0 未使用旧版 `MSR_KVM_SYSTEM_TIME` (`x86.c:1584, msrs.c:1280-1285`).
- **[源码确认 + 实测确认]** 当 `KVM_VCPU_TSC_OFFSET` 在全部 vCPU 写完后, 紧接着调 `KVM_SET_CLOCK`:
  - `kvm_vm_ioctl_set_clock` (`x86.c:4374-4375`) 当场执行 `pvclock_update_vm_gtod_copy(kvm)`, 立即观测到 `vcpus_matched == true`, 将 `ka->use_master_clock` 设为 `true`, 刷新 `(master_kernel_ns, master_cycle_now)` 并置 `ka->kvmclock_offset = data.clock - ka->master_kernel_ns`, 最后给全部 vCPU 挂 `KVM_REQ_CLOCK_UPDATE` (`x86.c:1643-1644`).
  - 即使第 1 个写 `KVM_VCPU_TSC_OFFSET` 的核上挂了 `KVM_REQ_MASTERCLOCK_UPDATE` (`x86.c:1134-1136`), 下次 `vcpu_enter_guest` 执行 `kvm_update_masterclock` (`x86.c:8169-8170`) 也仅是在保持 `kvmclock_offset` 不变的前提下重采最新 `(master_kernel_ns, master_cycle_now)`, 无任何时间跳变.
  - 本机实测 (`clock_tests::freeze_clock_and_shift_tsc_offset_preserves_master_clock` 与 `set_clock_after_tsc_offset_align_restores_master_clock`) 验证: 按此序调用后 `KVM_GET_CLOCK` 立即返回 `flags = 0xe` (`KVM_CLOCK_TSC_STABLE + KVM_CLOCK_REALTIME + KVM_CLOCK_HOST_TSC`), 而在错位状态先调 `KVM_SET_CLOCK` 则返回 `flags = 0x0`.

#### (3) 只平移 TSC offset 是否足够, 还是必须与 `KVM_SET_CLOCK` 配合

- **[源码确认 + 实测确认]** **绝对不够, 二者缺一不可!**
  - **证明 1 (为何只平移 `TSC_OFFSET` 不足以冻结 `kvmclock`)**: 在 `kvm_guest_time_update` (`x86.c:1890-1892`) 中:
    ```text
    hv_clock.tsc_timestamp = kvm_scale_tsc(master_cycle_now, ratio) + l1_tsc_offset
    hv_clock.system_time   = master_kernel_ns + kvmclock_offset
    ```
    guest 计算 `kvmclock` 时 (`linux/arch/x86/kernel/pvclock.c:77` -> `__pvclock_read_cycles`):
    ```text
    guest_tsc(t) - hv_clock.tsc_timestamp
      = (scale(host_tsc(t)) + l1_tsc_offset) - (scale(master_cycle_now) + l1_tsc_offset)
      = scale(host_tsc(t)) - scale(master_cycle_now)
    ```
    **`l1_tsc_offset` 在 `kvmclock` 公式中被完全代数抵消!** 不调 `KVM_SET_CLOCK` 更新 `ka->kvmclock_offset`, `kvmclock` 依然会前跳整段暂停时长 (`clock_tests` 实测: 暂停 60 ms 仅平移 `TSC_OFFSET` 后 `KVM_GET_CLOCK` 仍前进了 `60 ms`, 调 `KVM_SET_CLOCK(flags=0)` 后漂移归 `0 us`).
  - **证明 2 (为何只调 `KVM_SET_CLOCK` 不足以冻结 guest 时间)**: 现代 Linux guest 在暴露 `CONSTANT_TSC` + `NONSTOP_TSC` (Invariant TSC) 且 TSC 稳定时, `kvmclock_init` (`linux/arch/x86/kernel/kvmclock.c:365-368`) 会主动把 `kvm-clock` 的 rating 从 `400` 降为 **`299`** (低于 `tsc` 的 `300`), 使 guest 选用 **`tsc` (`RDTSC`) 作为主 clocksource**, 而 `sched_clock` 仍用 `kvm-clock` (`kvmclock.c:121`), LAPIC `TSC_DEADLINE` 定时器也直接比对 `RDTSC`! 若只冻结 `kvmclock` 而不平移 `TSC_OFFSET`, guest 内的 `CLOCK_MONOTONIC` (`tsc`) 会跳变整段暂停时长, `sched_clock` 却停滞, 二者撕裂且触发 clocksource watchdog 误杀 `tsc` 与 `TSC_DEADLINE` 提前到期.

#### (4) 操作顺序约束总结

```text
读 vCPU0 MSR_IA32_TSC 算 delta_tsc
  --> 全核写 KVM_VCPU_TSC_OFFSET (减同一 delta_tsc, 恢复 nr_vcpus_matched_tsc == N - 1)
  --> VM 级 KVM_SET_CLOCK (flags = 0, 当场激活 use_master_clock 并锁定 kvmclock_offset)
  --> 全核 KVM_KVMCLOCK_CTRL (忽略 -EINVAL, 置 PVCLOCK_GUEST_STOPPED)
  --> 全核重武装 LAPIC 定时器 (必须在 KVM_VCPU_TSC_OFFSET 之后!)
  --> (冷恢复另有) 全核写 MSR_KVM_WALL_CLOCK* (必须在 KVM_SET_CLOCK 之后!)
  --> 恢复 PIT2 -> 激活设备 Worker -> 放行 vCPU 进入 KVM_RUN
```

- **[实测确认]** 因 `vcpu0` 读 `tsc0_now` 到 `KVM_SET_CLOCK` 间隔仅数微秒 (`clock_tests` 实测 `tsc0_drift = 5 us`, `freeze_drift = 0 us`), 恢复进入 guest 后 `RDTSC` 与 `kvmclock` 均严格单调不倒退, 两者相对漂移在微秒级可忽略.

---

## 2. 问题 2: 内核 LAPIC 定时器在停靠期间的行为与延迟提取评估

### 2.1 双后端与三种模式在停靠期间的精确行为

- **[源码确认]** 内核 LAPIC 定时器 (`linux/arch/x86/kvm/lapic.c`) 拥有两个底层宿主定时器后端:
  1. **软件 `hrtimer` (`sw_timer`)**: 绑定宿主机 `CLOCK_MONOTONIC` (`HRTIMER_MODE_ABS_HARD`, `lapic.c:3139-3140`), 用于 AMD SVM、禁用 `preemption_timer`、或超时超出 32 位 VMX preemption timer 上限的场景. **vCPU 停靠在用户态期间, 该 `hrtimer` 不会暂停, 到期时在宿主机硬中断上下文执行 `apic_timer_fn` (`lapic.c:3096-3109`).**
  2. **Intel VMX Preemption Timer (`hv_timer`)**: `start_hv_timer` (`lapic.c:2279-2319`) 调用 `vmx_set_hv_timer` (`linux/arch/x86/kvm/vmx/vmx.c:8237-8275`), 将期限换算为**宿主机绝对物理 TSC** 存入 `vmx->hv_deadline_tsc = tscl + delta_tsc` (`vmx.c:8272`), 并取消软件 `hrtimer` (`lapic.c:2296`). 停靠用户态期间后台无 `hrtimer` 运行, 但一旦在另一颗宿主机物理 CPU 上发生 `vcpu_load` (`x86.c:2590, 2604-2605`), 会调用 `kvm_lapic_restart_hv_timer` -> `start_hv_timer` 提前检查并结算到期!

- **[源码确认 + 实测确认]** **核心纠偏: 到期后改写什么状态? 何时注入 `APIC_IRR`?**
  - 检视 `apic_timer_expired(apic, from_timer_fn)` (`lapic.c:2053-2089`):
    - 分支 1 (`lapic.c:2064`): `!from_timer_fn && apic->apicv_active && vcpu->wants_to_run` -- 停靠期间 `from_timer_fn == true` (hrtimer) 且任何非 `KVM_RUN` ioctl 下 `vcpu->wants_to_run == false` (`linux/virt/kvm/kvm_main.c:4580`), 故**恒为假**;
    - 分支 2 (`lapic.c:2070` -> `211-214`): `kvm_use_posted_timer_interrupt(vcpu)` 要求 `vcpu->mode == IN_GUEST_MODE`, 停靠期间为 `OUTSIDE_GUEST_MODE`, 故**恒为假**;
    - 实际落入 `lapic.c:2085-2088`: **绝不改写 `APIC_IRR`**, 仅修改以下内核私有字段:
      1. `apic->lapic_timer.pending`: 原子加 1 (且 `2058` 行 `if (atomic_read(&pending)) return;` 将其严格封顶为 `1`);
      2. `apic->lapic_timer.expired_tscdeadline`: 在 `TSC-deadline` 或 `hv_timer_in_use` 下设为 `ktimer->tscdeadline` (`lapic.c:2061-2062`);
      3. `vcpu->requests`: 置位 `KVM_REQ_UNBLOCK` (`lapic.c:2086`);
      4. 仅 `Periodic` 模式下, `apic_timer_fn` (`lapic.c:3103-3106`) 额外调用 `advance_periodic_target_expiration` (`lapic.c:2204-2241`) 推进 `target_expiration` 与 `tscdeadline` 并返回 `HRTIMER_RESTART` 持续空转.
  - `APIC_IRR` 的真正写入与 `tscdeadline` 清零推迟到下一次 `KVM_RUN` 内部的 `vcpu_run` -> `kvm_inject_pending_timer_irqs` -> `kvm_inject_apic_timer_irqs` -> `kvm_apic_inject_pending_timer_irqs` (`x86.c:8744-8745`, `lapic.c:2040-2051, 3203-3211`).
  - **三种模式状态变化对照**:

| LAPIC 定时器模式 | 停靠期间是否改写 `APIC_IRR` | 停靠期间实际变化的内核状态 | 延迟调 `KVM_GET_LAPIC` / `KVM_GET_MSRS` 能否读回暂停瞬间原值 |
| :--- | :--- | :--- | :--- |
| `TSC-deadline` (`APIC_LVT_TIMER_TSCDEADLINE`) | **否** (源码+实测确认) | 到期后 `pending = 1`、`expired_tscdeadline = tscdeadline`、`KVM_REQ_UNBLOCK`; `ktimer->tscdeadline` **保持不变** (`lapic.c:2045-2046` 仅在注入 `IRR` 时清零) | `MSR_IA32_TSC_DEADLINE` **仍为原值** (实测确认); 但内部 `pending` / `hv_deadline_tsc` / `hrtimer` 已过期或偏早 |
| `One-shot` (`APIC_LVT_TIMER_ONESHOT`) | **否** (源码+实测确认) | `target_expiration` 为宿主机 `CLOCK_MONOTONIC` 绝对值; 停靠期间 `apic_get_tmcct` (`lapic.c:1677-1684`) 按 `target_expiration - ktime_get()` 实时倒数直至钳位为 `0`; 到期后 `pending = 1`, `APIC_TMICT` 保持非零 | **不能!** 延迟调用 `KVM_GET_LAPIC` 读出的 `APIC_TMCCT` 已衰减甚至归 `0` (实测确认: `59998302 -> 0`), 剩余时间永久丢失 |
| `Periodic` (`APIC_LVT_TIMER_PERIODIC`) | **否** (源码+实测确认) | `hrtimer` 持续周期唤醒 `apic_timer_fn`, 置 `pending = 1` 并推进 `target_expiration` (`lapic.c:3103-3106`); `APIC_TMCCT` 按 `period` 取模漂移 (`lapic.c:1682`) | **不能!** 延迟调用 `KVM_GET_LAPIC` 的 `APIC_TMCCT` 相位已漂移 (虽然 `TMICT` 周期本身不变) |

### 2.2 平移 `KVM_VCPU_TSC_OFFSET` 时, 已武装的 deadline 定时器会不会被重算?

- **[源码确认 + 实测确认]** **不会!** `kvm_arch_tsc_set_attr` -> `__kvm_synchronize_tsc` -> `kvm_vcpu_write_tsc_offset` (`x86.c:1258-1283`, `vmx.c:2064-2067`, `svm.c:1030-1037`) 只改写 VMCS/VMCB 的 `TSC_OFFSET`, **完全不取消或重算 `hrtimer`, 也不更新 `vmx->hv_deadline_tsc`, 更不清除 `lapic_timer.pending`!**
- **[源码确认 + 实测确认]** 若只平移 `KVM_VCPU_TSC_OFFSET` 而不重武装 LAPIC 定时器, 存在 4 种具体表现 (其中情形 4 由本机 Intel Xeon 实测意外揭示):
  1. **已于暂停期到期 (`sw_timer` 到期或 `hv_timer` 遇跨核 `vcpu_load`)**: `pending == 1`, 恢复进入 `KVM_RUN` 后 `vcpu_run` (`x86.c:8744-8745`) 无视平移后的 `guest_tsc < tscdeadline`, 立即将定时器向量注入 `APIC_IRR` 并清零 `tscdeadline` (实测 `112 us` 提前触发!).
  2. **尚未到期但处于 `sw_timer` (`hrtimer`)**: `hrtimer` 仍挂在暂停前算好的宿主机 `CLOCK_MONOTONIC` 时间点, 比客体真实 deadline 提前整整暂停时长 `delta_pause` 触发.
  3. **尚未到期、处于 `hv_timer` 且 guest 忙跑 (不执行 `HLT`)**: `vmx_update_hv_timer` (`vmx.c:8291-8300`) 用当前宿主机 `rdtsc()` 比对旧 `vmx->hv_deadline_tsc`, 仍提前 `delta_pause` 触发 (实测: 设 `+140 ms` 暂停 `60 ms` 后仅 `79.95 ms` 即触发!).
  4. **唯一偶然逃逸 (不可依赖!)**: 在 Intel VMX `hv_timer` 下未到期、未跨 pCPU 迁移、且恢复后 guest 立即执行 `HLT` 进入 `vcpu_block` (`x86.c:8661-8663`) 时, `kvm_lapic_switch_to_sw_timer` -> `start_sw_tscdeadline` (`lapic.c:2108-2117`) 恰好用新 `l1_tsc_offset` 重算了 `hrtimer` (本机首轮实测观测到 `140.03 ms` 即源于此!). 该行为完全依赖硬件后端与客体指令序列, 不可作为设计依赖.

### 2.3 用户态如何修正三种模式, 让暂停期到期 "从未发生"

1. **`TSC-deadline` 模式**:
   - **Stage 2**: 读 `saved_deadline = MSR_IA32_TSC_DEADLINE` (与 `MSR_IA32_TSC` 合并 1 次 `KVM_GET_MSRS`). 若 `saved_deadline != 0`, 推荐立即写 `MSR_IA32_TSC_DEADLINE = 0` (`lapic.c:2749-2759` -> `hrtimer_cancel` + `cancel_hv_timer` + `pending = 0`), 使暂停期间零宿主机定时器中断、零 `expired_tscdeadline` 污染.
   - **Resume**: 在全部 vCPU 完成 `KVM_VCPU_TSC_OFFSET` 平移**之后**, 若 `saved_deadline != 0`, 写 `MSR_IA32_TSC_DEADLINE = saved_deadline`:
     - 若该 deadline 原本在暂停**之前**就已到期 (`saved_deadline <= guest_tsc_pause`), 此时 `saved_deadline <= guest_tsc_resume`, `start_hv_timer`/`start_sw_tscdeadline` 立刻合法补触发 (不丢中断);
     - 若该 deadline 原本落在暂停期间或更远未来 (`saved_deadline > guest_tsc_pause`), 此时 `saved_deadline > guest_tsc_resume`, 内核按新 `l1_tsc_offset` 精确重武装 (实测: 设 `+60 ms` 暂停 `85 ms`, 取消再恢复于 `60.016 ms` 触发; 即使 Stage 2 未取消让其先到期 `pending = 1`, Resume 重写 MSR 也能清 `pending` 并于 `60.014 ms` 精确触发!).
   - *注*: 若采用 "Stage 2 不取消、仅 Resume 重写 MSR" 的变体, 存在一个极窄边角: `kvm_set_lapic_tscdeadline_msr` (`lapic.c:2749-2759`) 清零了 `pending` 却**没有清零 `expired_tscdeadline`**! 若暂停恰好落在上一次定时器 ISR 尚未 EOI (`ISR` 中该向量仍为 1) 的窗口内, 下次进入 `kvm_wait_lapic_expire` (`lapic.c:2030-2037`) 可能读到过期的 `expired_tscdeadline` 扰动 `timer_advance_ns`. **Stage 2 主动写 `0` 停表可彻底消除该边角!**
2. **`One-shot` 模式 (`APIC_LVT_TIMER_ONESHOT`)**:
   - **Stage 2**: 通过 `KVM_GET_LAPIC` 保存 4 个定时器字段 (`LVTT`、`TMICT`、`TMCCT`、`TDCR`).
     - 若 **`TMICT > 0 && TMCCT > 0`** (活跃倒计时中): 写入副本将 `TMICT = 0, TMCCT = 0` 调 `KVM_SET_LAPIC` 停表 (`lapic.c:3337-3342` -> `cancel_apic_timer`, `pending = 0`, `expired_tscdeadline = 0`).
     - 若 **`TMICT > 0 && TMCCT == 0`** (已到期历史残留或停靠前刚到期): **不要调 `KVM_SET_LAPIC`!** 因为 KVM UAPI 不暴露 `pending`, `KVM_SET_LAPIC` 见到 `TMICT > 0 && TMCCT == 0` 会在 `set_target_expiration` (`lapic.c:2176-2181`) 强制设 `deadline = 0` 立即注入一次**虚假中断** (实测 `4.888 us` 触发, 见 `clock_tests::lapic_oneshot_zero_tmcct_set_lapic_causes_spurious_irq`). 保持不动对原地 Resume 最优: 已服务过的不会伪造中断, 刚到期未注入的 (`pending == 1`) 照常注入.
   - **Resume**: 仅对 Stage 2 停表的活跃 `One-shot` (`TMICT > 0 && TMCCT > 0`), 读取当前 `KVM_GET_LAPIC`, 叠入保存的 `LVTT`/`TMICT`/`TMCCT`/`TDCR`, 调用 `KVM_SET_LAPIC` (须在 `KVM_VCPU_TSC_OFFSET` 平移之后, 使 `lapic.c:2197` 写入的内部 `tscdeadline` 一致). 实测精准在 `60.015 ms` 触发.
3. **`Periodic` 模式 (`APIC_LVT_TIMER_PERIODIC`)**:
   - **Stage 2**: 若 `TMICT > 0`, 经 `KVM_GET_LAPIC` 保存 4 个定时器字段 (记录剩余相位 `TMCCT`), 并写 `TMICT = 0, TMCCT = 0` 调 `KVM_SET_LAPIC` 停掉宿主机周期 `hrtimer` (防止暂停期每秒 1000 次宿主机无用中断!).
   - **Resume**: 在 `KVM_VCPU_TSC_OFFSET` 平移之后, 叠回保存的 `LVTT`/`TMICT`/`TMCCT`/`TDCR` 调用 `KVM_SET_LAPIC` (实测首拍严格在剩余相位 `60.019 ms` 到达, `pending == 0` 无积压).

### 2.4 对 "完整状态延迟提取 (`Paused<Live> -> Paused<Frozen>`)" 正确性的评估

- **[源码确认 + 实测确认]** **若 Stage 2 不采集 LAPIC 定时器状态, 延迟提取是不正确的**: 一旦 guest 处于 `One-shot` 或 `Periodic` 模式 (例如早期启动阶段或未开启 `TSC_DEADLINE` CPUID), 暂停数秒后首次导出调 `KVM_GET_LAPIC` 会拍到 `TMCCT = 0` 或漂移后的相位, 彻底丢失暂停瞬间的定时器状态.
- **[源码确认 + 推断]** **最小立即采集集合 (保留 `Paused<Live> -> Paused<Frozen>` 延迟提取)**:
  在 Stage 2 的每核 `VcpuTimeAnchor` 中仅额外保存:
  - `tsc_offset: u64` (`KVM_GET_DEVICE_ATTR(KVM_VCPU_TSC_OFFSET)`)
  - `guest_tsc: u64` 与 `tsc_deadline: u64` (合并 1 次 `KVM_GET_MSRS`, 2 项)
  - `lapic_timer: LapicTimerAnchor { lvtt: u32, tmict: u32, tmcct: u32, tdcr: u32, disarmed: bool }` (1 次 `KVM_GET_LAPIC`, 只存 16 字节 + 1 布尔; 活跃时停表)
  - 导出 `Paused<Live> -> Paused<Frozen>` 时, 正常执行全套 `KVM_GET_*`, 并将锚点中的 `clock`、`pit2`、`tsc_offset`/`guest_tsc`、`tsc_deadline` 以及 `lapic_timer` 4 个字覆盖到提取出的 `FrozenKvmState` 中 (**保留导出时刻读出的 LAPIC `IRR`/`ISR`/`TMR`, 不覆盖整页 `kvm_lapic_state`**, 见第 4 节 IOAPIC `eoi_inject` 分析). 其余大块状态 (`XSAVE2` 2-11 KB、`CPUID2`、~100+ 项 `MSRS`、`REGS`/`SREGS`/`XCRS`/`DEBUGREGS`/`VCPU_EVENTS`/`MP_STATE`、`IRQCHIP`、脏页位图) 在纯 `Pause -> Resume` 场景完全免提取!

---

## 3. 问题 3: PIT2 `mode = 0xff` 停表与 PVH Linux Guest 风险评估

### 3.1 `mode = 0xff` 停表的确切语义与顺序约束

- **[源码确认]** `KVM_SET_PIT2` (`linux/arch/x86/kvm/i8254.c:688-708`) 持 `pit->pit_state.lock` 拷贝 `channels[0..2]` 与 `flags`, 然后对 `i = 0..3` 调用 `kvm_pit_load_count` -> `pit_load_count` (`i8254.c:365-401`):
  - 仅 `channel == 0` 驱动宿主机定时器 (`i8254.c:380-383`: `channel != 0` 仅写 `count_load_time = ktime_get()` 并直接返回);
  - `channels[0].mode` 为 `0`/`1`/`4` 时调用 `create_pit_timer(pit, val, 0)` (one-shot); 为 `2`/`3` 时调用 `create_pit_timer(pit, val, 1)` (periodic);
  - **其余任意值 (包括 `0xff`, 与 `kvm_pit_reset` 在 `i8254.c:636` 所用一致) 落入 `default: destroy_pit_timer(pit)` (`i8254.c:398-400`)!**
- **[源码确认]** `destroy_pit_timer(pit)` (`i8254.c:234-238`):
  ```c
  hrtimer_cancel(&pit->pit_state.timer);
  kthread_flush_work(&pit->expired);
  ```
  1. `hrtimer_cancel` 同步取消宿主机 `CLOCK_MONOTONIC` 定时器 (等待正在运行的 `pit_timer_fn` 硬中断回调结束);
  2. `kthread_flush_work(&pit->expired)` **同步等待** `kvm-pit/<pid>` 内核线程执行完已入队的 `pit_do_work` (`i8254.c:240-266`)!
  3. **两个极易忽视的细节**:
     - `destroy_pit_timer` **不会清零 `ps->pending` 或重置 `ps->irq_ack`** (清零发生在 `create_pit_timer` 调用的 `kvm_pit_reset_reinject`, `i8254.c:285-289, 342`). 这对停表安全: 因为 `hrtimer` 已停且已排空, 暂停期间绝不会再有 `pit_do_work` 运行; 等恢复调 `KVM_SET_PIT2` 重新激活周期模式时, `create_pit_timer` 自动清零 `pending = 0, irq_ack = 1`, 彻底避免暂停期积压中断风暴!
     - **`kthread_flush_work` 执行期间, 最后一拍已在途的 `pit_do_work` 仍可能调用 `kvm_set_irq(kvm, KVM_PIT_IRQ_SOURCE_ID, 0, 1->0)` 改写 PIC/IOAPIC/LAPIC `IRR`!** 因此 Stage 2 **必须先完成 PIT2 `mode = 0xff` 停表, 再采集任何 vCPU 的 `KVM_GET_LAPIC` 或 VM 的 `KVM_GET_IRQCHIP`** (源码确认).
- **[实测确认]** `clock_tests::pit2_mode_0xff_stops_background_irq_and_mode_0_rearms_spurious_irq` 实证: 周期 mode 2 在停靠 20 ms 期间由 `kvm-pit` 线程异步置位了 `PIC_MASTER.irr` bit 0; 写 `channels[0].mode = 0xff` 后清 `irr` 再静置 25 ms, `PIC_MASTER.irr` bit 0 恒为 `0`.

### 3.2 `mode = 0` One-shot 恢复伪造中断的根因与用户态修正

- **[源码确认 + 实测确认]** 两个叠加的内核事实共同造成了这一顽疾:
  1. **Guest 侧**: 现代 Linux 停用 PIT 时调用 `clockevent_i8253_disable()` (`linux/drivers/clocksource/i8253.c:104-135`), 顺序写 `outb(0x30, 0x43)` -> `outb(0, 0x40)` -> `outb(0, 0x40)` -> `outb(0x30, 0x43)`. KVM 收到计数 `0` (`0x10000`, 约 54.9 ms) 立刻启动 1 次 mode 0 one-shot; 54.9 ms 后到期停止 (`HRTIMER_NORESTART`), 此后整机整个生命周期 `channels[0].mode` 都保持为 **`0`**, `count` 保持为 **`0x10000`**.
  2. **KVM UAPI 侧 (重要新发现!)**: `kvm_pit_state2` **不记录 one-shot `hrtimer` 是否仍在运行**, 更关键的是 `pit_load_count` (`i8254.c:380-383`) **根本不给 channel 0 写 `count_load_time`** (`count_load_time` 仅在 `channel != 0` 的 381 行或 gate 上升沿 70 行被赋值; 实测确认到期后 `saved_expired_pit.channels[0].count_load_time == 0`!). 而 `KVM_SET_PIT2` 见到 `mode == 0` 无条件调 `create_pit_timer(pit, val, 0)` 重启 54.9 ms 定时器, 到期后凭空注入一次 GSI 0 中断 (实测确认 `mode0_spurious_reproduced = true`).
- **[源码确认 + 推断]** **用户态修正方法与代价**:
  - 无法通过 `count_load_time` 判断 channel 0 是否已到期;
  - **推荐的精准修正规则 (应用于原地 Resume 与冷恢复的 `KVM_SET_PIT2` 前)**:
    - 若 `saved_pit.channels[0].mode == 0xff`: Stage 2 本就无需停表, Resume 亦无需调用 `KVM_SET_PIT2`.
    - 若 `saved_pit.channels[0].mode == 2 || mode == 3` (periodic): Resume/冷恢复直接调用 `KVM_SET_PIT2(&saved_pit)` (自动重置 `pending = 0, irq_ack = 1`).
    - 若 `saved_pit.channels[0].mode == 0` (one-shot): 检查是否命中 Linux 禁用特征 -- **`channels[0].count == 0x10000` (或 `0`) 且 IRQ 0 在 PIC 主片 (`pic_master.imr & 1 != 0`) 与 IOAPIC (pin 0 与 pin 2 的 `redirtbl[pin].mask == 1`) 均处于屏蔽态**:
      - **命中**: 在 `KVM_SET_PIT2` 写入前将 `channels[0].mode` 保持为 `0xff` (原地 Resume 甚至可直接跳过 `KVM_SET_PIT2`, 因为 Stage 2 已置为 `0xff`!). 零虚假中断, 且不影响 guest 后续写 port `0x43`/`0x40` 重新编程 PIT (`i8254.c:481` 会覆盖 `s->mode`). 唯一理论副作用是若 guest 发 port `0x43` Read-Back 命令读 channel 0 status 字节, `i8254.c:192` 的 `c->mode << 1` 会返回非标准位 (现代 Linux 不发 PIT Read-Back).
      - **未命中** (例如 `nolapic_timer` 模式下 guest 正主动使用 PIT one-shot 且已取消屏蔽 IRQ 0): 保留 `mode = 0` 调用 `KVM_SET_PIT2`, 宁可多发一次 55 ms 内边沿也绝不丢活跃定时器中断导致 guest 挂死.

### 3.3 PVH 直接引导的现代 Linux Guest 是否还使用 PIT? 风险边界何在?

- **[源码确认]** 逐条追踪 Linux `v7.4-rc5` 客体内核在 PVH 直接引导下的全部时钟路径:
  1. **TSC 频率校准**: `kvmclock_init()` (`linux/arch/x86/kernel/kvmclock.c:346-356`) 在 `setup_arch` 阶段把 `x86_platform.calibrate_tsc` 与 `calibrate_cpu` 替换为 `kvm_get_tsc_khz` (直接由 `pvclock` 算频并置 `X86_FEATURE_TSC_KNOWN_FREQ`, `kvmclock.c:139-143`), `tsc_early_init()` (`linux/arch/x86/kernel/tsc.c:1442-1516`) 立即成功, **绝不走 `pit_hpet_ptimer_calibrate_cpu()`**.
  2. **Clocksource (时间源)**: `init_pit_clocksource()` 包裹在 `#ifndef CONFIG_X86_64` 中 (`linux/arch/x86/kernel/i8253.c:58-75`), **64 位 Linux 内核压根不编译 PIT clocksource**!
  3. **Clockevent (定时中断与 LAPIC 校准)**:
     - **路径 A (ACPI 设置 `ACPI_FADT_HW_REDUCED`)**: `acpi_generic_reduced_hw_init()` (`linux/arch/x86/kernel/acpi/boot.c:1407-1422`) 将 `x86_init.timers.timer_init = x86_init_noop` 且 `legacy_pic = &null_legacy_pic`. **整个启动与运行期间 Linux 一次都不会读写 0x40-0x43 端口, KVM `PIT2` 永远停留在初始 `mode = 0xff`!**
     - **路径 B (无 `HW_REDUCED_ACPI`, 如普通 FADT 或 MP 表)**: `hpet_time_init()` (`linux/arch/x86/kernel/time.c:57-65`) 调用 `pit_timer_init()` (`arch/x86/kernel/i8253.c:41-56`) -> `use_pit()` -> `apic_needs_pit()` (`linux/arch/x86/kernel/apic/apic.c:759-797`):
       - 只要 `tsc_khz != 0`、启用 IOAPIC、且 CPUID 同时暴露 **`X86_FEATURE_ARAT` (leaf `0x6.EAX[2]`)** 与 **`X86_FEATURE_TSC_DEADLINE_TIMER` (leaf `0x1.ECX[24]`)**, `apic_needs_pit()` 在 `786-787` 行直接返回 `false`!
       - 此时 `pit_timer_init()` **不注册 `i8253_clockevent`、也不注册 IRQ 0 (`time.c:60-61`)**, 仅调用一次 `clockevent_i8253_disable()` 留下 `mode = 0, count = 0x10000` (IRQ 0 屏蔽), 随后 `calibrate_APIC_clock()` 在 `apic.c:809-810` 见到 `TSC_DEADLINE_TIMER` 直接返回 `0`, 全程零 PIT 依赖.
- **[源码确认 + 推断]** **停表方案的风险边界**:
  1. **CPUID 遗漏风险**: 若 VMM 未向 vCPU 暴露 `X86_FEATURE_ARAT` 或 `X86_FEATURE_TSC_DEADLINE_TIMER`, `apic_needs_pit()` 返回 `true` (`apic.c:782-796`), Linux 启动期会短暂开启周期 PIT 校准/验证 LAPIC, 若恰在启动前几百毫秒内触发 Pause 则走周期停表分支 (由 `mode = 0xff` 正确覆盖).
  2. **特殊启动参数或非 Linux guest**: 用户手动传 `noapic`、`nolapic_timer`、`notsc`、`no-kvmclock`, 或运行 32 位 / 旧版 / BSD / 裸机微内核 guest 时, PIT 可能成为活跃周期或 one-shot 定时源; 此时上述修正规则会在周期模式正确停表+防风暴、在未屏蔽活跃 one-shot 模式下保守恢复保活性 (最大误差为一拍 <= 54.9 ms, 且不丢中断).
  3. **Channel 2 端口 `0x61` 校准**: 若罕见 guest 借 PIT channel 2 + speaker 端口 `0x61` 做短时忙等校准且恰在此时 Pause, `KVM_SET_PIT2` 会将 channel 2 的 `count_load_time` 重刷为 `ktime_get()` (`i8254.c:381`), 延长该次忙等 <= 55 ms; 现代 PVH Linux 不走该路径.
  4. **根本工程建议**: 为 PVH 直启 Linux guest 明确保证 CPUID 暴露 `ARAT` + `TSC_DEADLINE_TIMER` + `KVM_FEATURE_CLOCKSOURCE2`, 并在 ACPI FADT 中启用 `HW_REDUCED_ACPI` (或在未来演进至 `KVM_CAP_SPLIT_IRQCHIP`), 即可让 PIT2 在常规工作负载下全程 `mode = 0xff` 零介入.

---

## 4. 问题 4: 暂停期间无 vCPU 运行时自行变化的 KVM 内核态状态全量审计

全目录检索 `linux/arch/x86/kvm/` 全部 `hrtimer`、`kthread`、`workqueue`、`notifier` 及 `vcpu_load`/`put` 钩子, 逐项评估对延迟提取 (`Paused<Live> -> Paused<Frozen>`) 的影响:

| 内核状态 / 子系统 | 源码位置 | 停靠期间是否自行变化及触发机制 | 对延迟提取 (`Paused<Live> -> Paused<Frozen>`) 的影响与处置 |
| :--- | :--- | :--- | :--- |
| **`kvmclock` 基准时间与 `pvclock_gtod_notify`** | `x86.c:1676-1733, 6903-6955` | **[源码确认]** 客体 RAM 中的 `pvclock_vcpu_time_info` 与 `pvclock_wall_clock` **不会**在停靠期被内核异步改写 (仅 `vcpu_enter_guest` 与 `KVM_SET_MSRS` 写 RAM). 但 `get_kvmclock` 读值随宿主时钟持续前进; 且若暂停期宿主切换掉 TSC 时钟源, `pvclock_gtod_notify` -> `pvclock_gtod_work` 会给各核挂 `KVM_REQ_MASTERCLOCK_UPDATE`. | **已由 Stage 2 锚点覆盖**: 导出必须使用 Stage 2 保存的 `KVM_GET_CLOCK`, 严禁导出时重读 `KVM_GET_CLOCK` (规避 crosvm `do_snapshot` 与字节不幂等问题). |
| **各核 `MSR_IA32_TSC` (客体视角 TSC)** | `msrs.c:1968-1988`, `x86.c:1179-1183` | **[源码确认 + 实测确认]** 物理 `rdtsc()` 持续递增, 延迟调 `KVM_GET_MSRS(MSR_IA32_TSC)` 会读到停靠后的偏大值. | **已由 Stage 2 锚点覆盖**: 导出时将 `MSR_IA32_TSC` 替换为 Stage 2 采集的 `anchor.guest_tsc` (并保存 `tsc_offset`), 保证与 `clock_anchor` 处于同一时间切片. |
| **内核 LAPIC 定时器 (`hrtimer` / `hv_timer`)** | `lapic.c:1667-1685, 2053-2089, 3096-3109`, `vmx.c:8272` | **[源码确认 + 实测确认]** 不改 `APIC_IRR`, 但 `One-shot`/`Periodic` 的 `APIC_TMCCT` 实时递减归零/漂移, 到期置 `pending = 1` / `expired_tscdeadline` / `KVM_REQ_UNBLOCK`. | **破坏未加锚点的延迟提取; 必须纳入 Stage 2 最小锚点!** 导出时用 Stage 2 的 `tsc_deadline` 与 `LVTT`/`TMICT`/`TMCCT`/`TDCR` 覆盖, Stage 2 停表则顺带消除后台唤醒. |
| **内核 `PIT2` (`kvm-pit/<pid>` 与 `hrtimer`)** | `i8254.c:240-283, 112, 381` | **[源码确认 + 实测确认]** 周期模式下后台线程异步调 `kvm_set_irq` 篡改 PIC/IOAPIC/LAPIC `IRR` 并无界累加 `pending`; ch 1/2 计数依赖 `ktime_get()`. | **已由 Stage 2 停表 (`mode = 0xff`) 根除**: 停表并排空 `kvm-pit` 后后台完全静默, 导出使用 Stage 2 保存的 `saved_pit`. |
| **`steal time` (`vcpu->arch.st`)** | `x86.c:2059-2155, 2626-2700`, `virt/kvm/kvm_main.c:6510-6520` | **[源码确认]** (1) `record_steal_time` 仅在 `vcpu_enter_guest` (`x86.c:8228`) 执行; (2) `kvm_steal_time_set_preempted` 仅在 `vcpu->preempted == true` 时写客体 RAM 并标脏, 而 `kvm_sched_out` (`kvm_main.c:6517`) 要求 `vcpu->wants_to_run == true` -- 停靠期间任何非 `KVM_RUN` ioctl 下 `wants_to_run` 恒为 `false`, 故停靠期**绝不写客体 RAM 也绝不标脏页**; (3) 线程睡在 Condvar/futex 期间 `current->sched_info.run_delay` 不累积 (仅唤醒瞬间有微秒级 runnable 延迟). | **无影响.** |
| **`IOAPIC` `eoi_inject` 延迟工作** | `ioapic.c:521-537, 565-578, 727` | **[源码确认]** 仅当暂停前瞬间某电平触发引脚刚好命中 `10000` 次连续 EOI 风暴 (`IOAPIC_SUCCESSIVE_IRQ_MAX_COUNT`), 内核会挂一个 `HZ / 100` (~10 ms) `delayed_work` (`ioapic->eoi_inject`), 在停靠期触发 `ioapic_service` 置 `remote_irr = 1` 并向目标 vCPU 注入 `LAPIC IRR` (至多触发 1 次, 不会重复). | **极罕见, 但决定叠加策略**: 延迟导出阶段应统一采 `KVM_GET_IRQCHIP` 与各核 `KVM_GET_LAPIC` (使 `remote_irr` 与 `LAPIC IRR` 处于同一时刻一致), 仅把 Stage 2 的 4 个定时器字段叠写到导出 `LAPIC` 上, 不要把 Stage 2 的旧 `IRR` 与导出时的 `IOAPIC` 混拼! |
| **`PIC` (8259A)** | `i8259.c` 全文 | **[源码确认]** 无定时器、无工作线程、无 `ktime_get()`/`jiffies` 依赖. 只要 `PIT2` 已停表且无外部设备注中断, 完全静止. | **无影响.** |
| **跨物理核 `vcpu_load` 钩子** | `x86.c:2590-2624` | **[源码确认]** 若延迟导出由不同物理核 (或线程被调度迁移) 执行 `KVM_GET_*`, 会置 `KVM_REQ_MIGRATE_TIMER`、`KVM_REQ_STEAL_UPDATE`; 若 `hv_timer` 未停表还会调 `kvm_lapic_restart_hv_timer` 提前结算到期. | Stage 2 停掉 LAPIC 定时器 + 由各核自己线程执行导出可消除 `hv_timer` 提前结算与 VMCS 跨核迁移; `MIGRATE_TIMER`/`STEAL_UPDATE` 为良性内部请求. |
| **`PMU` (`pmu->need_cleanup`)** | `x86.c:2552-2555`, `pmu.c:660-700, 1028-1042` | **[源码确认]** 仅在下次 `vcpu_enter_guest` 清理闲置宿主 `perf_event`, 不改客体计数寄存器架构值. | **无影响.** |
| **`KVM_GET_SREGS` / `KVM_GET_VCPU_EVENTS` 异常 payload quirk** | `regs.c:476`, `x86.c:2951-2981` | **[源码确认]** 未开启 `KVM_CAP_EXCEPTION_PAYLOAD` 时, 读取操作本身会把待决 `#PF`/`#DB` payload 刷进 `CR2`/`DR6` 并清标志. | **必做防御**: 在 `KvmVm<NoIrqchip>::create` 默认启用 `KVM_CAP_EXCEPTION_PAYLOAD`, 彻底消除只读 ioctl 的写副作用. |
| **宿主机 S3/S4 休眠与非 `CONSTANT_TSC` `cpufreq`** | `x86.c:6894, 9863-9883` | **[源码确认]** S3/S4 物理 TSC 倒退会置 `backwards_tsc_observed` 与 `tsc_offset_adjustment` (`vcpu_load` 应用); 非 `CONSTANT_TSC` 调频挂 `KVM_REQ_CLOCK_UPDATE`. | **[推断]** 云端服务器常驻且具 `CONSTANT_TSC`, 正常不触发; 若需容错可在 `Resume` 前重检 `KVM_GET_CLOCK.flags` 告警. |
| **未启用扩展 (`Hyper-V stimer`、`Xen timer`、嵌套 VMX `preemption_timer`)** | `hyperv.c:976`, `xen.c:2373`, `vmx/nested.c:5453` | **[源码确认]** 各自持有独立 `CLOCK_MONOTONIC` `hrtimer`, 停靠期不停表. | 基线均未启用, 作为未来开启嵌套虚拟化或 Hyper-V 时的明确扩展边界. |

---

## 5. 问题 5: 冷快照恢复 (`Freeze` vs `AdvanceRealtime`) 与原地暂停的统一

### 5.1 统一数据模型

将快照与原地暂停统一为同一套不可变时间锚点语义:

```text
ClockAnchor (VM 级, Stage 2 采集并序列化入快照):
  - clock: kvm_clock_data      // 含 clock, flags, realtime, host_tsc
  - pit2: kvm_pit_state2       // 停表前的原始 PIT2 状态
  - tsc_khz: u32               // 统一 guest TSC 频率 (供跨机缩放与 AdvanceRealtime 换算)

VcpuClockAnchor (每核, Stage 2 本地采集):
  - tsc_offset: u64            // KVM_VCPU_TSC_OFFSET (同机暂停平移基准 & 跨核相对偏斜记录)
  - guest_tsc: u64             // MSR_IA32_TSC (暂停瞬间客体 TSC 值)
  - tsc_deadline: u64          // MSR_IA32_TSC_DEADLINE
  - lapic_timer: { lvtt, tmict, tmcct, tdcr, disarmed }
```

### 5.2 三条路径的统一恢复序列对照

原地 `Pause -> Resume` 本质上就是 **"冷恢复 `Freeze` 模式在同机复用 `VmFd`/`VcpuFd` 时的特化 (跳过寄存器全量重装, 仅执行增量平移与重武装)"**:

| 阶段 | 原地 `Pause -> Resume` (`Freeze`) | 冷恢复 `Freeze` (默认) | 冷恢复 `AdvanceRealtime` (可选 / 热迁移) |
| :--- | :--- | :--- | :--- |
| **前序准备** | 已有 `VmFd`、`VcpuFd`、memslot 与寄存器 | Phase 1-5: 建 VM (开启 `KVM_CAP_EXCEPTION_PAYLOAD`, 若跨机频差超容差则在 `created_vcpus == 0` 调 VM 级 `KVM_SET_TSC_KHZ`) -> 建 memslot -> 建 irqchip/PIT2 -> 建 vCPU | 同冷恢复 `Freeze` |
| **第一轮每核状态** | 跳过 (寄存器仍在内核) | `CPUID2 -> REGS -> SREGS -> MP_STATE -> XSAVE2 -> XCRS -> DEBUGREGS -> LAPIC -> MSRS (批 1: 含 MSR_IA32_TSC 与 MSR_KVM_SYSTEM_TIME*, 扣下 MSR_IA32_TSC_DEADLINE 与 MSR_KVM_WALL_CLOCK*)` | 同冷恢复 `Freeze` |
| **跨核 TSC 对齐 / 平移** | vCPU 0 重读 `MSR_IA32_TSC` 算 `delta_tsc`; 全核写 `KVM_VCPU_TSC_OFFSET = old_offset[i] - delta_tsc` | 读取 vCPU 0 当前 `base_offset = KVM_VCPU_TSC_OFFSET`; 全核写入 `base_offset + (saved.offset[i] - saved.offset[0])` (正常匹配态下全核等于 `base_offset`) | 校验 `saved.clock.flags` 含 `KVM_CLOCK_REALTIME`; 读当前宿主 `CLOCK_REALTIME` 计算 `delta_ns = now_real.saturating_sub(saved.realtime)`, 换算 `delta_tsc = u128(delta_ns) * tsc_khz / 1_000_000`; 全核一步到位写入 `base_offset + (saved.offset[i] - saved.offset[0]) + delta_tsc` |
| **VM 级 `KVM_SET_CLOCK`** | `clock = anchor.clock`, `flags = 0` (清 `REALTIME`) | `clock = saved.clock`, `flags = 0` (清 `REALTIME`) | `clock = saved.clock`, `realtime = saved.realtime`, **`flags = KVM_CLOCK_REALTIME`** (内核自动前推 `now_real - saved.realtime`) |
| **第二轮每核收尾** | 全核 `KVM_KVMCLOCK_CTRL` (忽略 `-EINVAL`) -> 重武装 LAPIC (`TSC_DEADLINE` 或活跃 `One-shot`/`Periodic` `KVM_SET_LAPIC`) | 全核写 `MSRS (批 2)`: 非零 `MSR_KVM_WALL_CLOCK*`、非零 `MSR_IA32_TSC_DEADLINE` -> `KVM_SET_VCPU_EVENTS` -> `KVM_KVMCLOCK_CTRL` (忽略 `-EINVAL`) | 同冷恢复 `Freeze` (此时 `l1_tsc_offset` 已前推 `delta_tsc`, 故落在 `delta_ns` 内的旧 `TSC_DEADLINE` 自动立即到期补发, 远期 deadline 按剩余时长重武装; `KVM_KVMCLOCK_CTRL` 必调防 softlockup!) |
| **PIT2 与 IRQChip** | 按 §3.2 规则恢复 `PIT2` | 按 §3.2 规则调 `KVM_SET_PIT2` -> `KVM_SET_IRQCHIP` (PIC1/PIC2/IOAPIC) -> 单次 `KVM_SET_GSI_ROUTING` -> 绑 `irqfd`/`ioeventfd` -> 设备恢复与通知中断 (如 VMGenID) | 同冷恢复 `Freeze` (若某核处于活跃 `One-shot` LAPIC timer 且 `delta_ns` 超出剩余 `TMCCT`, 可将待写 `LAPIC` 的 `TMCCT` 归 `0` 使之立即到期以对齐 `AdvanceRealtime` 语义) |

### 5.3 与 `docs/drafts/lifecycle-survey.md` §3.2 第 1 条的一致性核验

- **[源码确认 + 实测确认]** 对照 `docs/drafts/lifecycle-survey.md:226-227` (§3.2 第 1 条) 与 `docs/drafts/lifecycle-survey/linux-kvm.md:312-339` (§3.3 #6、§3.4):
  1. **`MSR_IA32_TSC_DEADLINE` 写入时机完全一致, 且进一步泛化到 `AdvanceRealtime`**:
     - `kvm_set_lapic_tscdeadline_msr` (`lapic.c:2108-2119, 2749-2759`) 与 `vmx_set_hv_timer` (`vmx.c:8246-8272`) 都在写入当场采样 `kvm_read_l1_tsc(vcpu, rdtsc())`.
     - 无论是 `Freeze` 的跨核对齐还是 `AdvanceRealtime` 的 `delta_tsc` 前推, 把 `MSR_IA32_TSC_DEADLINE` 放在跨核 `KVM_VCPU_TSC_OFFSET` 完成之后写入, 均能一次性按最终 `l1_tsc_offset` 正确武装 (本机 `clock_tests` 实测确认).
  2. **`MSR_KVM_WALL_CLOCK*` 写入时机完全一致, 并明确了两种模式下的精确语义**:
     - `kvm_write_wall_clock` (`msrs.c:1242-1273, 1666-1679`) 在 `KVM_SET_MSRS` 当场计算 `wall_nsec = kvm_get_wall_clock_epoch(kvm) = now_real - get_kvmclock_ns(kvm)` (`x86.c:1960-1974`) 并写入 guest RAM; 随后的 `KVM_SET_CLOCK` 绝不回写 guest RAM (`clock_tests::wall_clock_msr_must_follow_set_clock` 实测确认逆序会造成整段 `3600 s` 启动纪元偏差!).
     - 放在 `KVM_SET_CLOCK` 之后时:
       - **`AdvanceRealtime`**: `now_real - (saved_clock + delta_ns) == saved_realtime - saved_clock`, 精确复原快照前的原始启动纪元;
       - **`Freeze`**: `now_real - saved_clock` 顺延了 `delta_ns`, 使 `wall_clock + kvmclock == now_real`. Linux guest 常规运行靠软件 timekeeping 递增 `CLOCK_REALTIME` (不会读取 `pvclock_wall_clock`, 故客体墙钟仍随冻结的 `kvmclock`/`tsc` 保持冻结, 直至 NTP/ptp_kvm 校准); 仅当 guest 主动调 `kvm_get_wallclock()` (`linux/arch/x86/kernel/kvmclock.c:62-68`) 或恰好在 `wrmsrq` 与 `pvclock_read_wallclock` 两行之间被拍快照时才读该页, 写入新纪元可保证读出合理墙钟而非快出 `T_uptime` 的错误值.
  3. **额外核验的一处细微点 (`KVM_VCPU_TSC_OFFSET` vs `KVM_SET_CLOCK` 在 `AdvanceRealtime` 中的先后)**:
     - 与 `linux/Documentation/virt/kvm/devices/vcpu.rst:277-305` 及 Cloud Hypervisor (`hypervisor/src/kvm/mod.rs:1191-1223`) 先 `KVM_SET_CLOCK` 后 `KVM_VCPU_TSC_OFFSET` 不同, 本方案采用**"一步到位先调全核 `KVM_VCPU_TSC_OFFSET` (含 `delta_tsc`), 后调 `KVM_SET_CLOCK`"**;
     - **[源码确认 + 实测确认]** 优势在于 `KVM_SET_CLOCK` 执行 `pvclock_update_vm_gtod_copy` 时全核 TSC 偏移已严格匹配, 当场激活 `use_master_clock` (`flags = 0xe`), 与 `lifecycle-survey.md` §3.2 第 1 条的顺序 100% 一致, 无须在两套模式间颠倒顺序!

---

## 6. 问题 6: 四个参考实现对照与已知缺陷

### 6.1 问题 1-5 横向对照表

| 维度 | QEMU (`e138ee8ccd`) | Cloud Hypervisor (`4ba01039f`) | Firecracker (`965ce68f7`) | crosvm (`9596d8cb7`) | 本项目推荐方案 |
| :--- | :--- | :--- | :--- | :--- | :--- |
| **Q1 原地 `Pause -> Resume` 虚拟时间策略** | 冻结 `QEMU_CLOCK_VIRTUAL` (`system/cpu-timers.c:125-136`)、调 `KVM_GET_CLOCK` + `kvm_synchronize_all_tsc` (`hw/i386/kvm/clock.c:213-221`), 恢复调 `KVM_SET_CLOCK(flags=0)` + 全核 `KVM_KVMCLOCK_CTRL` (`clock.c:192-204`); **不调 `KVM_VCPU_TSC_OFFSET`** (`kvm_put_msrs` 在 `KVM_PUT_RUNTIME_STATE` 甚至不回写 `MSR_IA32_TSC`, `target/i386/kvm/kvm.c:4272-4273`) | `pause` 捕 `SavedClock` (补填 `KVM_CLOCK_REALTIME`) + vCPU 0 `MSR_IA32_TSC` (`hypervisor/src/kvm/mod.rs:1142-1155`, `vmm/src/vm.rs:2847-2905`); 原地 `resume` **保留 `KVM_CLOCK_REALTIME`** 前推 `kvmclock` 且不平移 `TSC_OFFSET` (`mod.rs:1191-1196`), 全核调 `KVM_KVMCLOCK_CTRL` (`cpu.rs:2810-2816`) | 原地 `pause_vm` 仅每核调 `KVM_KVMCLOCK_CTRL` (`vstate/vcpu.rs:279-280`), **不调用 `KVM_GET_CLOCK`/`KVM_SET_CLOCK` 也不平移 `TSC_OFFSET`** (虚拟时间在暂停期间照常前跳) | `SuspendVm` 调 `KVM_KVMCLOCK_CTRL` (`hypervisor/src/kvm/mod.rs:1063-1077`) + `KVM_GET_CLOCK` (`vm_control/src/lib.rs:2311-2321`); `ResumeVm` 调 `KVM_SET_CLOCK(flags=0)` (`lib.rs:2373-2381`, `kvm/x86_64.rs:1303-1310`); **不平移 `TSC_OFFSET`** | 严格冻结虚拟时间: Stage 2 采 `KVM_GET_CLOCK` + 各核 `TSC_OFFSET`/`MSR_IA32_TSC`; Resume 先全核同量平移 `KVM_VCPU_TSC_OFFSET` -> `KVM_SET_CLOCK(flags=0)` -> 全核 `KVM_KVMCLOCK_CTRL` (忽略 `-EINVAL`) |
| **Q2 暂停期内核 LAPIC 定时器与延迟提取** | 惰性同步 (`vcpu_dirty`), 停靠期不停止内核 LAPIC 定时器; `kvm_get_apic_state` / `kvm_put_apic_state` **根本不读写 `APIC_TMCCT`** (`hw/i386/kvm/apic.c:59-60, 88-95`), 恢复时 `TMCCT` 恒为 0 | 延迟至 `snapshot()` 并行提取全核 `KVM_GET_LAPIC` (`vmm/src/vm.rs:2996-2998`, `kvm/mod.rs:2862`), 停靠期不停 LAPIC 定时器 (`One-shot`/`Periodic` `TMCCT` 衰减); 仅冷恢复 `Advance` 下重读重写 `MSR_IA32_TSC_DEADLINE` (`mod.rs:1225-1245`) | 延迟至 `save_state()` 提取 `KVM_GET_LAPIC` 与 `MSRS` (`arch/x86_64/vcpu.rs:678-684`), 停靠期不停 LAPIC 定时器; 导出时对 `MSR_IA32_TSC_DEADLINE == 0` 保守替换为 `MSR_IA32_TSC` 并拆入 `DEFERRED_MSRS` 末批 (`vcpu.rs:53-59, 482-537`) | 延迟至 `do_snapshot` 提取 `LAPIC`/`MSRS` (`vm_control/src/lib.rs:2624-2640`), 停靠期不停 LAPIC 定时器; 冷恢复含 Intel APICv 4.11..6.5.11 `KVM_SET_LAPIC` 清 PIR 的 `KVM_SIGNAL_MSI` 重注补丁 (`devices/src/irqchip/kvm/x86_64.rs:88-101`) | Stage 2 采 `MSR_IA32_TSC_DEADLINE` + `LAPIC` 定时器 4 字并停表 (`TSC_DEADLINE=0` 或 `TMICT=0`); Resume 按模式精确重武装 (`One-shot` 零 `TMCCT` 不调 `SET_LAPIC`); 导出叠回锚点定时器字段, 保障延迟提取 100% 正确 |
| **Q3 `PIT2` 停表与 `mode = 0` 伪造中断** | 启用内核 `PIT2` (`hw/i386/kvm/i8254.c:73`), `vm_stop` 调 `KVM_GET_PIT2` 但**不停表** (`i8254.c:289-293`), `vm_start` 调 `KVM_SET_PIT2` (`i8254.c:285-288`, 清 `pending` 但触发 `mode = 0` 伪造中断), 且错用 ch 0 为 0 的 `count_load_time` (`i8254.c:161`) | 强制 `KVM_CAP_SPLIT_IRQCHIP` (用户态 IOAPIC, **无内核 `PIT2`**), 彻底规避内核 PIT2 竞态与伪造中断 | 启用内核 `PIT2` (`arch/x86_64/vm.rs:172-178`), `pause_vm` **不停表** (停靠期后台不停跑), 仅 `save_state`/`restore_state` 原样 `GET_PIT2`/`SET_PIT2` (`vm.rs:140, 183`), 无 `mode = 0` 修正 | 默认 Split IRQChip (用户态 `Pit` 随 `SleepDevices` 停表); 若启用 `KvmKernelIrqChip` (`devices/src/irqchip/kvm/x86_64.rs:125-126`), `SuspendVm` **不停内核 `PIT2`**, 无 `mode = 0` 修正 | Stage 2 先 `GET_PIT2` 并写 `mode = 0xff` 停表排空 `kvm-pit`; Resume/冷恢复对命中 Linux 禁用特征 (`mode=0, count=0x10000`, IRQ 0 全屏蔽) 保持 `mode = 0xff`, 周期/活跃 one-shot 正常恢复; 推荐 ACPI `HW_REDUCED_ACPI` |
| **Q4 停靠期其他状态变化与幂等性** | `clock_valid` + `vm_stopped` + `runstate_paused` 可变布尔位多处耦合, `-incoming -S` 下可覆写迁入态 (`clock.c:333`, `i8254.c:136`) | `SavedClock` 在 `pause` 固定复用, 但其余寄存器按需在 `snapshot()` 提取 (受停靠期 `LAPIC TMCCT` 漂移影响) | 仅在 `save_state()` 提取, 连续两次快照重调 `GET_CLOCK`/`GET_MSRS`/`GET_LAPIC` 字节不幂等 | `SuspendVm` 缓存 `pvclock`, 但 `do_snapshot` 按需读 `TSC`/`LAPIC`/`PIT` 致连续两次快照字节不一致 (`e2e_tests/tests/suspend_resume.rs:26-42`) | typestate `Paused<Live> -> Paused<Frozen>` 缓存一次提取的不可变状态, 导出零 ioctl 且字节级幂等; `KvmVm::create` 默认开 `KVM_CAP_EXCEPTION_PAYLOAD`; 导出时 `IRQCHIP` 与 `LAPIC IRR` 同刻采集 |
| **Q5 冷恢复时钟模式与 MSR 写序** | 仅 `Freeze` 语义 (迁入后调 `KVM_SET_CLOCK(flags=0)`); `kvm_arch_put_registers` 把 `MSR_IA32_TSCDEADLINE` 放在末尾 (`kvm.c:5832`), 但 `MSR_KVM_WALL_CLOCK` 在 `kvm_put_msrs` (`kvm.c:4276`) 先于 `vm_start` 的 `KVM_SET_CLOCK` | 支持 `Preserve` (清 `REALTIME`) 与默认 `Advance` (`REALTIME` + 前推 `TSC_OFFSET` + 重写 `TSC_DEADLINE`, `kvm/mod.rs:1179-1246`); 但 `set_state` 里 `set_tsc_khz` 晚于 `set_lapic` (`mod.rs:3132-3137`), `MSR_KVM_WALL_CLOCK*` 亦早于 `restore_guest_clock`, 且 `Preserve` 不做多核 `TSC_OFFSET` 对齐 | 支持 `clock_realtime: false` (默认) / `true` (`arch/x86_64/vm.rs:141-151`); `builder.rs:601-626` 先 `restore_state` (含 `MSR_IA32_TSC_DEADLINE` 与 `MSR_KVM_WALL_CLOCK*`) -> 后 `synchronize_tsc_offsets` -> 最后 `KVM_SET_CLOCK` | 仅 `Freeze` (`ClockState` 仅存 `clock: u64`, 丢弃 `realtime`/`host_tsc`, `hypervisor/src/lib.rs:629-632`); `do_restore` 先 `restore_irqchip` (`SET_LAPIC`) -> 后 `vcpu.restore` (`SET_SREGS` + `SET_MSRS`) -> `ResumeVm` 才 `SET_CLOCK` (`vm_control/src/lib.rs:2728-2766`) | 统一支持 `Freeze` (默认) 与 `AdvanceRealtime`; 严格执行两轮写 MSR: 第一轮状态 (扣下 `WALL_CLOCK*` 与 `TSC_DEADLINE`) -> 跨核 `TSC_OFFSET` 对齐/前推 -> `KVM_SET_CLOCK` -> 第二轮写 `WALL_CLOCK*` 与 `TSC_DEADLINE` -> `VCPU_EVENTS` -> `KVM_KVMCLOCK_CTRL` |

### 6.2 各参考实现已确认的具体缺陷汇总 (源码确认)

1. **QEMU**:
   - `hw/i386/kvm/apic.c:59-60, 88-95`: 读写 LAPIC 完全忽略 `APIC_TMCCT`, 导致暂停/迁移后 `One-shot`/`Periodic` 剩余计数丢失 (one-shot 立即触发, periodic 重置整周期);
   - `hw/i386/kvm/i8254.c:136, 161, 285-293`: 暂停不停内核 PIT2 后台线程; 错误地按 `count_load_time` 换算 ch 0 (内核 ch 0 恒为 0); `-incoming -S` 下 `vm_stopped` 初值为 `false`, 首次 `info pit` 或二次迁移会用未初始化内核态覆盖迁入态;
   - `hw/i386/kvm/clock.c:333`: `-incoming -S` 下 `runstate_paused` 初值为 `false`, 触发 `kvmclock_pre_save` 重读覆盖迁入时钟;
   - `target/i386/kvm/kvm.c:4272-4276`: 普通 `Pause -> Resume` (`KVM_PUT_RUNTIME_STATE`) 不恢复 `MSR_IA32_TSC`, 且冷恢复时 `MSR_KVM_WALL_CLOCK` 早于 `vm_start` 的 `KVM_SET_CLOCK`.
2. **Cloud Hypervisor**:
   - `hypervisor/src/kvm/mod.rs:3132-3137`: `set_state` 在 `set_lapic` **之后**才调 `set_tsc_khz`, 导致 `set_lapic` 用错误旧频率换算定时器周期;
   - `hypervisor/src/kvm/mod.rs:1185-1190`: `SnapshotClockMode::Preserve` 直接 `set_clock` 后返回, 既不做多核 `TSC_OFFSET` 对齐也不重写 `MSR_IA32_TSC_DEADLINE` 与 `MSR_KVM_WALL_CLOCK*`;
   - `hypervisor/src/kvm/mod.rs:1191-1223`: `Advance` 模式先调 `KVM_SET_CLOCK` 后调 `KVM_VCPU_TSC_OFFSET` (若恢复前各核偏移未匹配, `KVM_SET_CLOCK` 当场关闭 `use_master_clock`), 且用 vCPU 0 的 `offset` 覆盖所有核, 丢弃任何核间 `TSC_ADJUST` 偏斜;
   - `vmm/src/vm.rs:2929`: `KVM_SET_CLOCK` 晚于 `set_state` 中的 `MSR_KVM_WALL_CLOCK*` 写入.
3. **Firecracker**:
   - `src/vmm/src/lib.rs:540-548`: 原地 `Pause -> Resume` 不冻 `kvmclock`、不平移 `TSC_OFFSET`、不停内核 `PIT2` 也不停多队列 `blk_worker`;
   - `src/vmm/src/builder.rs:601-626`: 三重顺序瑕疵 -- (a) `MSR_IA32_TSC_DEADLINE` 在 `restore_state` 中写完后才调 `synchronize_tsc_offsets`, 若 vCPU 1..N 偏移被调整则 deadline 定时器未重算; (b) `MSR_KVM_WALL_CLOCK*` 在 `KVM_SET_CLOCK` 之前写入, 导致 guest RAM 里的 `pvclock_wall_clock` 启动纪元快出整段快照前运行时长; (c) `clock_realtime = true` 时仅前推 `kvmclock` 而不前推 `TSC_OFFSET` 与重算 `TSC_DEADLINE`, 使 `RDTSC` 与 `kvmclock` 撕裂!
4. **crosvm**:
   - `vm_control/src/lib.rs:2566-2620`: 对 `Running` VM 直接 `do_snapshot` 漏调 `vm.get_pvclock()`, 写出 `pvclock = None` 致冷恢复丢失 `kvmclock`;
   - `vm_control/src/lib.rs:2373-2382`: `ResumeVm` 仅冻结 `kvmclock`, 不平移 `TSC_OFFSET` 也不修正 LAPIC 定时器;
   - `vm_control/src/lib.rs:2730-2766` + `hypervisor/src/x86_64.rs:278-306`: 冷恢复先 `restore_irqchip` (`KVM_SET_LAPIC`) 后 `vcpu.restore` (`KVM_SET_SREGS` + `KVM_SET_MSRS`), 违背 `SET_SREGS` 早于 `SET_LAPIC` 的硬依赖 (破坏 x2APIC ID/LDR 与 CR8 TPR), 且 `MSR_KVM_WALL_CLOCK*` 早于 `ResumeVm` 的 `KVM_SET_CLOCK`, `restore_timekeeping` 在 KVM 上为空实现 (`kvm/x86_64.rs:1156-1159`).

---

## 7. `/dev/kvm` 实测记录

探针代码位于 `crates/vmm/src/kvm/clock_tests.rs` (仅 `#[cfg(test)]`, 通过 `crates/vmm/src/kvm/mod.rs` 引入).
环境: `Linux 7.0.0-44-generic`, Intel Xeon 6982P-C (192 CPUs, `preemption_timer=Y`, `enable_apicv=Y`).
校验: `cargo test -p vmm --offline kvm::clock_tests` 连续 3 轮 9/9 全绿 (单轮耗时 `0.43-0.44 s`), `cargo +nightly fmt --all -- --check` 通过, `cargo clippy -p vmm --all-targets --offline` 零新增警告.

| 探针用例 (`crates/vmm/src/kvm/clock_tests.rs`) | 验证目标与激励 | 实测观测值 | 锁定的事实 |
| :--- | :--- | :--- | :--- |
| `freeze_clock_and_shift_tsc_offset_preserves_master_clock` | 2 vCPU 暂停 `60 ms`; 验证 `KVM_KVMCLOCK_CTRL` 未激活返 `EINVAL`、单平移 `TSC_OFFSET`、`TSC_OFFSET + SET_CLOCK(flags=0)`、`SET_CLOCK(REALTIME)` | `flags=0xe`, `elapsed=60ms`, `after_tsc_only=60ms`, `freeze_drift=0us`, `tsc0_drift=5us`, `advance=60ms` | **[实测确认]** 仅平移 `TSC_OFFSET` 不冻 `kvmclock`; 两者配合可零漂移冻结并立即保持 `TSC_STABLE + HOST_TSC + REALTIME` (`0xe`) |
| `set_clock_after_tsc_offset_align_restores_master_clock` | 2 vCPU 初始 TSC 错位 `5 s` (超出 1 s slop), 对照对齐前/后调 `KVM_SET_CLOCK` | `flags_before=0x0`, `flags_after=0xe` | **[实测确认]** 冷恢复必须先跨核对齐 `KVM_VCPU_TSC_OFFSET` 再调 `KVM_SET_CLOCK`, 否则丢失 master clock |
| `tsc_deadline_expiry_while_parked_and_rearm_after_tsc_shift` | 武装 `+50/+60 ms` deadline 后停靠 `80/85 ms`: (A) 不重写 MSR; (B) 到期后重写 MSR; (C) Stage 2 写 `0` 停表再恢复 | 停靠期 `IRR=0` 且 MSR 未清零; (A) `premature=112.041us`; (B) `rearm_after_expiry=60.014ms`; (C) `cancel_then_restore=60.016ms` | **[实测确认]** 停靠期到期不改 `IRR` 不清 `tscdeadline`; 平移 `TSC_OFFSET` 不清 `pending`/不重算 deadline; Stage 2 停表或 Resume 重写 MSR 均可精确复原 |
| `tsc_deadline_unexpired_during_pause_fires_early_without_rewrite` | 绑核 + 忙跑客体 (`sti; jmp $`), 武装 `+140 ms`, 暂停 `60 ms` (未到期), 平移 `TSC_OFFSET` 后对照是否重写 MSR | `early_without_rewrite=79.951ms`, `fixed_with_rewrite=140.011ms` | **[实测确认]** 即使暂停期未到期, VMX `hv_timer` 缓存的宿主机 `hv_deadline_tsc` 仍使其提前 `60 ms` 触发; 重写 `MSR_IA32_TSC_DEADLINE` 精确恢复为 `140 ms` (顺带验证了此前用 `sti; hlt` 时 `vcpu_block` 偶然经 `sw_timer` 重算的硬件路径差异) |
| `lapic_oneshot_tmcct_decays_while_parked_and_saved_lapic_restores_it` | 武装 `60 ms` one-shot, 停靠 `85 ms`, 对比 Stage 2 采集与延迟采集, 再回写 Stage 2 `kvm_lapic_state` | `tmcct_at_pause=59998302`, `tmcct_late=0` (`IRR=0`), `tmcct_restored=59997782`, `elapsed=60.015ms` | **[实测确认]** 停靠期 `One-shot` `TMCCT` 归零破坏未加锚点的延迟提取; Stage 2 保存并回写 `KVM_SET_LAPIC` 可精确恢复剩余时长 |
| `lapic_oneshot_zero_tmcct_set_lapic_causes_spurious_irq` | `5 ms` one-shot 正常触发并服务完毕 (`TMICT=5M, TMCCT=0`), 再原样调 `KVM_SET_LAPIC` | `spurious_irq_elapsed=4.888us` | **[实测确认]** 对 `(TMICT > 0, TMCCT == 0)` 调 `KVM_SET_LAPIC` 会立即伪造 1 次虚假中断; 原地 Resume 对该形态必须跳过 `KVM_SET_LAPIC` |
| `lapic_periodic_stop_at_pause_and_restore_preserves_remaining_phase` | 武装 `60 ms` periodic, Stage 2 采锚点并写 `TMICT=0` 停表, 停靠 `85 ms` 后回写锚点 | `tmcct_at_pause=59998091`, 停表期 `IRR=0, TMCCT=0`, `restored_first_tick=60.019ms` | **[实测确认]** `TMICT=0` 可彻底停掉周期 `hrtimer`, Resume 调 `KVM_SET_LAPIC` 精确还原剩余相位 |
| `pit2_mode_0xff_stops_background_irq_and_mode_0_rearms_spurious_irq` | PIT2 周期 mode 2 停靠 `20 ms` -> `mode=0xff` 停表 -> one-shot `mode=0` 到期后查 `count_load_time` 并重放 `SET_PIT2` | `periodic_mutated_irr=true`, `mode_0xff_stopped=true`, `ch0_count_load_time=0`, `mode0_spurious_reproduced=true` | **[实测确认]** 周期 PIT2 停靠期异步污染 `PIC.irr`; `mode=0xff` 彻底停表; ch 0 `count_load_time` 恒为 `0`; `mode=0` 重放伪造 IRQ 0, 改写 `mode=0xff` 可消除 |
| `wall_clock_msr_must_follow_set_clock` | 模拟运行时长 `3600 s`, 对比 `MSR_KVM_WALL_CLOCK_NEW` 在 `KVM_SET_CLOCK` 前/后写入的客体 RAM `pvclock_wall_clock.sec` | `wc_sec_wrong=1797241409`, `wc_sec_right=1797237809`, `diff_sec=3600` | **[实测确认]** `MSR_KVM_WALL_CLOCK_NEW` 先于 `KVM_SET_CLOCK` 会使启动纪元偏差整整 `T_uptime`, 且随后的 `KVM_SET_CLOCK` 不刷新客体内存 |

---

## 8. `lifelab` 后续探针计划 (L2 场景具体设计)

`clock_tests.rs` 已在无 guest 内核的裸 `/dev/kvm` 层面锁定内核 ABI 事实; 下一步 `lifelab` **L2** 需在完整 VMM + 真实 PVH Linux guest (至少 2 vCPU, 分别覆盖 `preemption_timer=Y` 与多核调度) 下执行端到端集成验证:

| 用例编号 | 场景与激励 | 核心断言 (全部须自动化校验) |
| :--- | :--- | :--- |
| **L2-1** | **真实 SMP Linux guest 长暂停原地恢复 (`Freeze`)**: 2 vCPU PVH Linux guest 内运行测试程序, 跨 10 s `Pause -> Resume` 前后分别采样 `CLOCK_MONOTONIC`、`CLOCK_BOOTTIME`、`RDTSC` (固定核 + 跨核迁移)、`/sys/.../current_clocksource` 与 `dmesg` | (1) `CLOCK_MONOTONIC`、`CLOCK_BOOTTIME` 与 `RDTSC` 换算增幅均 `< 500 ms` (扣除 10 s 暂停时长) 且严格单调不倒退; (2) 跨核连续 `RDTSC` 无负跳变; (3) `current_clocksource` 未被 watchdog 降级; (4) `dmesg` 无 `soft lockup`、`rcu_sched self-detected stall`、`clocksource watchdog` 告警 |
| **L2-2** | **guest `nanosleep` / `timerfd` 跨暂停定时精度**: guest 内同时开启 `200 ms` 与 `1500 ms` `CLOCK_MONOTONIC` 定时器 (`TSC-deadline` 驱动), 发起后 `50 ms` 触发 `Pause` 停顿 `3 s` 再 `Resume` | 恢复后 `200 ms` 定时器在 `~150 ms` (非立即!) 唤醒, `1500 ms` 定时器在 `~1450 ms` (非提前!) 唤醒; 校验 `MSR_IA32_TSC_DEADLINE` 在暂停期已停表且零宿主唤醒 |
| **L2-3** | **延迟提取 (`Paused<Live> -> Paused<Frozen>`) 字节级幂等与长暂停一致性**: 进入 `Paused<Live>` -> 等待 `5 s` -> 首次 `export_snapshot` (转 `Paused<Frozen>`) -> 再等 `2 s` 二次 `export_snapshot` -> 对比两份快照并冷恢复验证 | (1) 两份 `FrozenKvmState` 序列化字节完全一致 (SHA-256 相等), 且二次导出零 KVM ioctl; (2) 对强制启用 `One-shot` / `Periodic` LAPIC 定时器的 guest (如禁用 `TSC_DEADLINE` CPUID), 冷恢复后剩余倒计时与暂停瞬间一致, 未衰减归零 |
| **L2-4** | **`PIT2` 停表与 `mode = 0` 守卫端到端验证**: (a) 正常 PVH Linux (分别测有/无 `HW_REDUCED_ACPI`) 统计 `/proc/interrupts` IRQ 0 跨 10 轮 `Pause -> Resume` 增量; (b) 引导加 `nolapic_timer` 强制使用 PIT 周期/one-shot 跑 5 s `Pause -> Resume` | (a) 有 `HW_REDUCED_ACPI` 时 `PIT2.channels[0].mode == 0xff`; 无 `HW_REDUCED_ACPI` 时 `mode == 0, count == 0x10000`, 10 轮暂停恢复 IRQ 0 增量为 `0`; (b) `nolapic_timer` 下 5 s 暂停恢复无 IRQ 0 风暴 (增量 <= 1), 且恢复后定时中断继续正常推进不挂死 |
| **L2-5** | **冷快照恢复双模式 (`Freeze` vs `AdvanceRealtime`) 与 `wall_clock`**: 暂停导出快照, 等待 `5 s`, 分别以 `Freeze` 与 `AdvanceRealtime` 冷恢复至新进程 (含模拟异频 `KVM_SET_TSC_KHZ` 缩放场景) | (1) `Freeze`: `CLOCK_MONOTONIC` 与 `RDTSC` 均冻结在快照点, `KVM_CLOCK_TSC_STABLE` 保持, `kvm_get_wallclock` 无 `+T_uptime` 跳变; (2) `AdvanceRealtime`: `CLOCK_MONOTONIC` 与 `RDTSC` 同步前推 `~5 s` (两者无撕裂), `dmesg` 无 softlockup, 落在 `5 s` 内的 `timerfd` 恢复后立即触发, `10 s` 远期 `timerfd` 在 `~5 s` 后触发 |
| **L2-6** | **`Busy(Pausing)` 经 `Resume` 显式中止**: 在 Stage 1 尚未收齐 Worker 时发 `Resume` 中止暂停 | 确认未进入 Stage 2 (未写 `PIT2 mode = 0xff`、未停 LAPIC、未调 `KVM_SET_CLOCK`), guest 时钟连续运行零异常 |

---

## 9. 对 `docs/drafts/lifecycle-concurrency.md` §4.1 Stage 2 与 §4.2 的修订建议

> 本步不修改 `docs/drafts/lifecycle-concurrency.md`, 仅列出待合入的精确修订项.

1. **修正 §4.1 Stage 2 中关于 LAPIC 定时器改写 `IRR` 的事实表述 (`docs/drafts/lifecycle-concurrency.md:253` 与 `§9.2` 第 1 条 `434` 行)**:
   - 将 "内核 LAPIC 定时器的 `hrtimer` 在暂停期间仍按宿主机物理时间运行, 长时间暂停后可能到期并改写 `IRR`" 修订为:
     "内核 LAPIC 定时器停靠期间到期**不会改写 `APIC_IRR`** (仅置内部 `pending = 1`、`expired_tscdeadline` 与 `KVM_REQ_UNBLOCK`), 但: (a) 平移 `KVM_VCPU_TSC_OFFSET` 不会重算已武装的 `TSC-deadline` (`hrtimer` 与 VMX `hv_timer`) 或清除 `pending`, 须在恢复时重写 `MSR_IA32_TSC_DEADLINE`; (b) `One-shot`/`Periodic` 模式的 `APIC_TMCCT` 按 `CLOCK_MONOTONIC` 实时衰减, 不在 Stage 2 采集会破坏延迟提取."
2. **明确 §4.1 Stage 2 (`docs/drafts/lifecycle-concurrency.md:251-254`) 的精确执行顺序与最小时间锚点内容**:
   - 规定 Stage 2 严格按以下三步原子推进 (不可被 `Resume` 中止, 因为中止仅发生在 Stage 1):
     1. **先停 `PIT2`**: `vmm-main` 调 `KVM_GET_PIT2` 保存原状态, 若 `channels[0].mode != 0xff` 则写入 `mode = 0xff` 调 `KVM_SET_PIT2` 销毁 `hrtimer` 并同步排空 `kvm-pit` 线程 (必须在任何 `KVM_GET_LAPIC` / `KVM_GET_IRQCHIP` 之前);
     2. **每核本地采集时间锚点并停表**: 各已停靠 vCPU 在自己线程读 `KVM_VCPU_TSC_OFFSET`、`KVM_GET_MSRS([MSR_IA32_TSC, MSR_IA32_TSC_DEADLINE])` 与 `KVM_GET_LAPIC` (仅存 4 个定时器字段 `LVTT`/`TMICT`/`TMCCT`/`TDCR`), 并对活跃定时器停表 (`TSC-deadline != 0` 写 `0`; `Periodic` 或 `One-shot` 且 `TMICT > 0 && TMCCT > 0` 写 `TMICT = 0`);
     3. **采 VM 级时钟**: `vmm-main` 调 `KVM_GET_CLOCK` 保存 `kvm_clock_data`, 随后签发 `AllParked` 迁入 `Guest::Paused(Paused<Live>)`.
3. **补充 `Paused<Live> -> Paused<Frozen>` 延迟提取的叠加规则 (`docs/drafts/lifecycle-concurrency.md:253`)**:
   - 明确首次导出时按 `MP_STATE` 首提的严格序采集全部寄存器、LAPIC 与 IRQCHIP, 并用 Stage 2 锚点中的 `clock`、`pit2`、`tsc_offset`/`guest_tsc`、`tsc_deadline` 以及 `lapic` 定时器 4 寄存器覆盖实时读值 (保留导出时刻同步采集的 `LAPIC IRR` 与 `IOAPIC remote_irr` 一致性), 最后采集 KVM 脏页位图;
   - 同时注明创建 VM 阶段默认启用 `KVM_CAP_EXCEPTION_PAYLOAD`, 保证延迟提取与原地恢复均无 `CR2`/`DR6` 改写副作用.
4. **细化 §4.2 `Paused -> Running` (`Resume`) 第 1 步的精确顺序 (`docs/drafts/lifecycle-concurrency.md:258-261`)**:
   - 将第 1 步展开为明确子序:
     1. vCPU 0 本地重读 `MSR_IA32_TSC` 算出全 VM 统一 `delta_tsc`;
     2. 全核本地写入 `KVM_VCPU_TSC_OFFSET = old_offset[i].wrapping_sub(delta_tsc)`;
     3. `vmm-main` 以 `flags = 0` (清 `KVM_CLOCK_REALTIME`) 调用 `KVM_SET_CLOCK`;
     4. 全核本地调用 `KVM_KVMCLOCK_CTRL` (忽略 `-EINVAL`);
     5. 全核本地按模式恢复 LAPIC 定时器 (`TSC-deadline` 写保存的 `MSR_IA32_TSC_DEADLINE`; `Periodic` 或活跃 `One-shot` 叠写 4 定时器字调 `KVM_SET_LAPIC`; `One-shot` 零 `TMCCT` 跳过 `KVM_SET_LAPIC`);
     6. `vmm-main` 按 `mode = 0` 守卫规则恢复 `PIT2`, 并恢复宿主 `chardev` 输入.
5. **在 §4.1 第 6 条与 §4.2 交叉注明 Stage 1 中止与 Stage 2 的边界 (`docs/drafts/lifecycle-concurrency.md:249`)**:
   - 明确 `Resume` 对 `Busy(Pausing)` 的显式中止仅发生在 Stage 1 期间 (尚未执行 Stage 2 的停表与时间锚点采集), 因此中止路径不涉及 `TSC_OFFSET` 平移、LAPIC 重武装或 `PIT2` 恢复; 一旦 Stage 1 完成进入原子 Stage 2, 机器即落入 `Guest::Paused`, 随后的 `Resume` 走 §4.2 标准恢复路径.

# Linux KVM 生命周期 ABI 与 x86 内核实现调研报告 (commit `d06ce6f1eb5e`)

> 状态: M0 原始调研报告, 由研究子代理生成, 引用未全部人工核对.

基线源码: `linux` (commit `d06ce6f1eb5e`).
交叉核对文档: `/code/dragonball-evolved/docs/drafts/lifecycle-research.md`、`/code/dragonball-evolved/docs/drafts/snapshot.md`、`/code/dragonball-evolved/docs/kvm-boot-ordering.md` 以及现有封装 `/code/dragonball-evolved/crates/vmm/src/kvm/vcpu.rs`、`/code/dragonball-evolved/crates/vmm/src/kvm/kick.rs`.

---

## 1. Q2: `KVM_RUN`、`immediate_exit`、`complete_userspace_io`、多段拆分 I/O 与内核态 `HLT`

### 1.1 `complete_userspace_io` 与 `immediate_exit` (`-EINTR`) 的精确执行顺序

**内核事实**:

1. **通用入口单次采样 `immediate_exit`**:
   在 `linux/virt/kvm/kvm_main.c:4578-4580` (`kvm_vcpu_ioctl` 的 `case KVM_RUN`):
   ```c
   vcpu->wants_to_run = !READ_ONCE(vcpu->run->immediate_exit__unsafe);
   r = kvm_arch_vcpu_ioctl_run(vcpu);
   vcpu->wants_to_run = false;
   ```
   `kvm_run->immediate_exit` 在进入 `KVM_RUN` 时被采样一次并取反存入 `vcpu->wants_to_run` (对应文档 `linux/Documentation/virt/kvm/api.rst:6813-6823`).

2. **`kvm_arch_vcpu_ioctl_run` 内部的严格先后顺序**:
   在 `linux/arch/x86/kvm/x86.c:8967-9084`:
   - **特例 (`KVM_MP_STATE_UNINITIALIZED` 的 AP 核)**: 在 `8984-8988` 行最先检查 `if (!vcpu->wants_to_run) { r = -EINTR; goto out; }`. 因为处于 `UNINITIALIZED` 的 AP 核不可能存在未完成的 `complete_userspace_io`, 直接返回 `-EINTR` (注: 此路径不修改 `kvm_run->exit_reason`).
   - **常规路径 (`RUNNABLE` / `HALTED` / `INIT_RECEIVED` 等)**:
     1. `9017-9050` 行: 校验并同步 `kvm_dirty_regs` (`sync_regs`)、用户态 irqchip 下的 `cr8`、以及嵌套虚拟化下的 `exception_from_userspace`.
     2. **`9052-9061` 行 (先执行 `complete_userspace_io`)**:
        ```c
        if (unlikely(vcpu->arch.complete_userspace_io)) {
            int (*cui)(struct kvm_vcpu *) = vcpu->arch.complete_userspace_io;
            vcpu->arch.complete_userspace_io = NULL;
            r = cui(vcpu);
            if (r <= 0)
                goto out;
        }
        ```
        先清空 `vcpu->arch.complete_userspace_io = NULL`, 再调用回调 `cui(vcpu)`. **若 `r <= 0` (`r == 0` 表示本次指令还需要再次退回用户态处理下一段 I/O, `r < 0` 表示错误), 直接 `goto out` 返回用户态, 根本不会走到下面的 `wants_to_run` 检查!**
     3. **`9063-9066` 行 (后检查 `immediate_exit`)**:
        ```c
        if (!vcpu->wants_to_run) {
            r = -EINTR;
            goto out;
        }
        ```
        只有当 `complete_userspace_io` 为 `NULL` 或其返回值 `r > 0` (当前指令的用户态 I/O 已彻底收尾) 时, 才会到达此处并返回 `-EINTR`, 从而在调用 `kvm_x86_vcpu_pre_run(vcpu)` (`9068` 行) 与 `vcpu_run(vcpu)` (`9072` 行) **之前**退出, 保证绝不进入 guest 态执行下一条指令.

---

### 1.2 x86 全部 `complete_userspace_io` 回调清单及返回值 (`0` vs `> 0`) 语义

**内核事实**:
遍历 `linux/arch/x86/kvm/` 全部源码, `vcpu->arch.complete_userspace_io` 共存在 **21 个**回调函数:

| 回调函数 | 定义位置 | 触发的 `exit_reason` | 返回 `> 0` (进 `wants_to_run` / `vcpu_run`) | 返回 `0` (不检查 `wants_to_run`, 立即再次退回用户态) |
| :--- | :--- | :--- | :--- | :--- |
| `complete_fast_pio_in` | `linux/arch/x86/kvm/x86.c:6665-6685` | `KVM_EXIT_IO` (单次 `IN`) | 把 `pio_data` 写入 `RAX` 并推进 `RIP` 后返回 `1` | 永不返回 `0` (仅在单次 `GUESTDBG_SINGLESTEP` 触发 `#DB` exit 时可能由 `kvm_skip_emulated_instruction` 返回 `0`) |
| `complete_fast_pio_out` | `linux/arch/x86/kvm/x86.c:6630-6638` | `KVM_EXIT_IO` (单次快速 `OUT`) | 清 `pio.count = 0` 并推进 `RIP` 后返回 `1` | 同上, 正常永不返回 `0` |
| `complete_fast_pio_out_port_0x7e` | `linux/arch/x86/kvm/x86.c:6624-6628` | `KVM_EXIT_IO` (端口 `0x7e` quirk) | `RIP` 已在退出前推进, 清 `pio.count = 0` 返回 `1` | 永不返回 `0` |
| `complete_emulated_pio` | `linux/arch/x86/kvm/x86.c:8860-8866` | `KVM_EXIT_IO` (模拟器路径 `IN` / `REP INS`) | 拷贝 `pio_data` 到目标寄存器或 guest RAM, 更新 `RDI`/`RCX`/`RIP` 后返回 `1` | 仅当 `INS` / `REP INS` 的目标地址 `ES:RDI` 恰好落在 **MMIO** 区域时, 写回阶段触发 `vcpu->mmio_needed = 1`, 重挂 `complete_emulated_mmio` 并返回 `0` (`x86.c:6557-6563`) |
| `complete_emulated_mmio` | `linux/arch/x86/kvm/x86.c:8886-8928` | `KVM_EXIT_MMIO` | 所有 fragment 的所有 8B 切片均已走完, 且重入模拟器没有产生新的 MMIO write 时返回 `1` | (1) 当前 fragment 剩余 `frag->len > 8` (如 16B SSE / 32B AVX MMIO, 每次切 8B); (2) 跨页非对齐 MMIO 还有下一个 fragment (`mmio_cur_fragment < mmio_nr_fragments`, `KVM_MAX_MMIO_FRAGMENTS == 2`, `linux/include/linux/kvm_host.h:86`); (3) **RMW 指令** (如 `ADD [mmio], eax` 或 `MOVS [mmio_dst], [mmio_src]`) 读阶段完成后在 `complete_emulated_io` 内进入写阶段, 再次置 `mmio_needed = 1` 并重挂 `complete_emulated_mmio` 返回 `0` (`x86.c:6557-6563, 8921-8927`) |
| `complete_hypercall_exit` | `linux/arch/x86/kvm/x86.c:7397-7405` (及 `vmx/tdx.c:1175`) | `KVM_EXIT_HYPERCALL` (`KVM_HC_MAP_GPA_RANGE`) | 把 `hypercall.ret` 写入 `RAX` 并推进 `RIP` 返回 `1` | 正常不返回 `0` |
| `complete_fast_msr_access` / `complete_fast_rdmsr` / `complete_fast_rdmsr_imm` | `linux/arch/x86/kvm/msrs.c:985-1003` | `KVM_EXIT_X86_RDMSR` / `WRMSR` | 写回目标寄存器 (若无错) 并推进 `RIP` (或注入 `#GP`) 返回 `1` | 正常不返回 `0` |
| `complete_emulated_msr_access` / `complete_emulated_rdmsr` | `linux/arch/x86/kvm/msrs.c:974-983` | 模拟器触发的 `KVM_EXIT_X86_RDMSR` / `WRMSR` | 写回结果并通过 `EMULTYPE_SKIP` 推进 `RIP` (或注入 `#GP`) 返回 `1` | 正常不返回 `0` |
| `complete_userspace_buslock` | `linux/arch/x86/kvm/svm/svm.c:3366-3379` | `KVM_EXIT_X86_BUS_LOCK` (AMD SVM) | 置 `bus_lock_counter = 1` 返回 `1` | 永不返回 `0` |
| `kvm_hv_syndbg_complete_userspace` / `kvm_hv_hypercall_complete_userspace` | `linux/arch/x86/kvm/hyperv.c:342-350, 2431-2434` | `KVM_EXIT_HYPERV` | 写回状态/返回值并推进 `RIP` 返回 `1` | 正常不返回 `0` |
| `kvm_xen_hypercall_complete_userspace` | `linux/arch/x86/kvm/xen.c:1454-1462` | `KVM_EXIT_XEN` | 写回 `RAX` 并推进 `RIP` 返回 `1` | 正常不返回 `0` |
| `complete_sev_es_emulated_mmio` / `outs` / `ins` | `linux/arch/x86/kvm/x86.c:10910-10950, 11001-11010, 11037-11048` | SEV-ES `KVM_EXIT_MMIO` / `KVM_EXIT_IO` | 全部字节传输完毕返回 `1` | 剩余分片或跨 `PAGE_SIZE` 批次未完时重挂自身并返回 `0` |
| `snp_complete_psc_msr` / `snp_complete_one_psc` / `snp_complete_req_certs` | `linux/arch/x86/kvm/svm/sev.c:3776-3790, 3871-3888, 4305-4326` | SEV-SNP `KVM_EXIT_HYPERCALL` 等 | 处理完毕返回 `1` | `snp_complete_one_psc` 还有下一批 PSC range 时重挂自身返回 `0` (`sev.c:3993-3994`) |
| `tdx_complete_vmcall_map_gpa` / `pio_out` / `pio_in` / `mmio_read` / `get_td_vm_call_info` / `simple` | `linux/arch/x86/kvm/vmx/tdx.c:1200-1241, 1360-1380, 1418-1431, 1513-1530, 1562-1566` | TDX hypercall / IO / MMIO | 完成返回 `1` | `tdx_complete_vmcall_map_gpa` 在大范围 GPA 拆分未完且无中断待处理时重挂自身返回 `0` (`tdx.c:1234-1235`) |

**极其关键的 `REP` 字符串 PIO 内核细节 (容易与多段 MMIO 混淆)**:
- **`REP OUTS` 到用户态端口**: 在 `linux/arch/x86/kvm/emulate.c:3552-3559, 5527-5566` 与 `linux/arch/x86/kvm/x86.c:6548-6556, 6575-6605` 中, 模拟器每次只从 `DS:RSI` 读 1 个元素 (`count = 1`) 发起 `KVM_EXIT_IO (OUT)`. 因为 `!vcpu->arch.pio.in`, `x86_emulate_instruction` **直接清零 `vcpu->arch.pio.count = 0`, 保持 `writeback = true`, 且不挂载 `complete_userspace_io` (保持为 `NULL`)**! 在退回用户态之前, `RSI` 已步进 1 项、`RCX` 已减 1, 若剩余 `RCX > 0` 则 `RIP` 保持指向 `REP OUTS` 指令本身 (若 `RCX == 0` 则 `RIP` 已推进到下一条指令). 这与真实 x86 CPU 在 `REP` 迭代边界响应中断的架构状态完全一致!
- **`REP INS` 从用户态端口**: 在 `linux/arch/x86/kvm/emulate.c:1359-1392` 中, `pio_in_emulated` 会按 `n = min3(页内剩余字节, sizeof(ctxt->io_read.data)/size [1024B 缓冲], RCX)` 批量发起一次 `KVM_EXIT_IO (IN, count = n)`, 此时 `writeback = false` 并挂载 `complete_emulated_pio`. 当用户态填好这 `n` 项并再次调用 `KVM_RUN` 时, `complete_emulated_pio` 把这 `n` 项全部写回 guest RAM (`ES:RDI`), 将 `RDI` 推进 `n` 项、`RCX` 减去 `n` (若 `DF == 1` 则在内核态经 `EMULATION_RESTART` 循环消费完这 `n` 项缓冲, 见 `emulate.c:5547-5556` 与 `x86.c:6567-6569`); 若此时 `RCX` 仍大于 `0`, `emulate.c:5558` 执行 `goto done; /* skip rip writeback */`, `x86_emulate_instruction` 完成寄存器写回并返回 **`r = 1`** (而非 `0`!). 也就是说, **只要 `ES:RDI` 是普通 RAM 而非 MMIO, `REP INS` 在单次重入 `KVM_RUN` 后 `complete_emulated_pio` 就会返回 `1` 并命中 `-EINTR` 停在合法的架构迭代边界上 (`RIP` 仍指向 `REP INS`, `RCX` 为剩余计数)**!

---

### 1.3 对 `/code/dragonball-evolved/docs/drafts/snapshot.md` §2 假设的逐项核验

**内核事实与推论**:

- **(a) 单段 PIO / 单段 `<= 8B` 普通 MMIO**:
  `snapshot.md` 的假设**完全成立**. 用户态填妥读缓冲后置 `kvm_run->immediate_exit = 1` 并调用 `KVM_RUN`:
  1. `complete_userspace_io` 先执行 (`x86.c:9052-9055`), 完成 `RAX` / 目标通用寄存器 / XMM 寄存器写回并推进 `RIP`, 清零 `emulate_regs_need_sync_to_vcpu = false`, 返回 `r = 1`;
  2. 紧接着 `if (!vcpu->wants_to_run)` (`x86.c:9063-9066`) 立即返回 `-EINTR`, **零 guest 指令被额外执行**.

- **(b) 多段拆分 MMIO (跨页 MMIO、`> 8B` SSE/AVX MMIO、对 MMIO 地址的 RMW 指令、或目标地址为 MMIO 的 `INS`)**:
  1. **此时调用一次带 `immediate_exit = 1` 的 `KVM_RUN` 会返回什么?**
     **不会返回 `-EINTR`, 而是返回 `0` (`Ok`), 且 `kvm_run->exit_reason` 为下一段的 `KVM_EXIT_MMIO`!** 因为 `complete_emulated_mmio` 返回 `r = 0`, 在 `linux/arch/x86/kvm/x86.c:9056-9057` 直接 `if (r <= 0) goto out;` 跳过了 `9063` 行的 `wants_to_run` 检查!
     - **与本项目现有代码的精确耦合**: 检查 `/code/dragonball-evolved/crates/vmm/src/kvm/vcpu.rs:78-89`, `KvmVcpu::run()` **只在收到 `EINTR` 时才将 `immediate_exit` 清零, 在收到 `Ok(exit)` 时保留 `immediate_exit == 1` 不变**! 这意味着只要 vCPU 循环在 `Pausing` 期间对每次新产生的 `IoIn`/`IoOut`/`MmioRead`/`MmioWrite` 继续正常转发给 `vmm-main` 服务并再次调用 `KVM_RUN`, 有界步数内 (单条 x86 指令最多跨 2 页 x 32B/8B x 读写两阶段 <= 10 次 MMIO 退出) 最后一段 `complete_emulated_mmio` 必返回 `1`, 随即同一次 `KVM_RUN` 命中 `9063` 行返回 `VcpuExit::Interrupted` (`-EINTR`)!
     - **对 `snapshot.md` 措辞的修正建议**: `/code/dragonball-evolved/docs/drafts/snapshot.md:24` 目前写的是 "完成当前在途 `VcpuSlowExit` 后, 必须再次进入 `KVM_RUN` (带 `immediate_exit = 1`) 收到 `-EINTR`". 必须明确为一个 **`while` 收敛循环** (而非单次 `KVM_RUN` 调用): 只要再次 `KVM_RUN` 返回的仍是下一段 `Io*`/`Mmio*` 而非 `Interrupted` (`-EINTR`), vCPU 必须继续走完剩余分片直至真正拿到 `Interrupted`, 才允许上报 `VcpuQuiesced`!

  2. **若 VMM 不重入 `KVM_RUN` (或半途放弃剩余分片) 直接调用 `KVM_GET_REGS` / `KVM_GET_VCPU_EVENTS` 做快照, 会丢失或损坏什么状态?**
     内核没有任何 UAPI 导出 `vcpu->arch.complete_userspace_io`、`vcpu->arch.pio`、`pio_data`、`vcpu->mmio_needed`、`mmio_cur_fragment`、`mmio_fragments[]` 以及 `vcpu->arch.emulate_ctxt` (`linux/Documentation/virt/kvm/api.rst:6965-6977`):
     - **单次 Fast `PIO IN` / `PIO OUT`**: `RIP` 尚未推进 (`x86.c:6637, 6684`). 对 `OUT`, 宿主设备已执行写出副作用, 但快照保存的是未推进的 `RIP`, 恢复后会**重复执行同一条 `OUT`**; 对 `IN`, 宿主设备已弹出 FIFO 数据放入 `pio_data`, 但未写入 `RAX`, 恢复后**丢失本次读值并再次读设备**.
     - **单段或多段 `MMIO Read` / `Emulated PIO IN`**: `writeback` 被置为 `false` (`x86.c:6553, 6561`), `RIP` 仍停在当前指令, 已完成的若干读分片暂存在内核私有的 `ctxt->mem_read` 缓存中, 目标寄存器尚未写入; 恢复后整条指令从头重新执行, 导致之前已读过的 MMIO 分片被**重复读取**.
     - **最致命的数据静默损坏 -- 多段 `MMIO Write` (如跨页 `MOV [0xfff], eax` 或 16B `MOVUPS [mmio], xmm0`) 或 RMW `MMIO` 的写阶段**:
       请看 `linux/arch/x86/kvm/x86.c:5260-5267` 与 `6557-6605`: 对于 `MMIO Write` (`vcpu->mmio_is_write == 1`), `writeback` 为 **`true`**! **KVM 在第一次退回用户态报出第 1 段 `KVM_EXIT_MMIO (write)` 之前, 就已经把 `RIP` 推进到了下一条指令 (`x86.c:6590`)!** 如果此时只处理了第 1 段 write 就不调 `KVM_RUN` 收敛第 2 段直接调 `KVM_GET_REGS`, 保存下来的 `RIP` **已经是下一条指令的地址**! 快照恢复后 guest 直接从下一条指令跑, **第 2 段 MMIO 写入永久丢失且不可恢复**!
       (附: 若在原地 `Paused -> Resume` 期间不调 `KVM_RUN` 就对半途模拟态 vCPU 调用了 `KVM_SET_REGS`, `regs.c:104-105` 还会置 `emulate_regs_need_sync_from_vcpu = true`, 破坏模拟器上下文.)

---

### 1.4 内核态 `HLT` (`kvm_vcpu_halt` / `KVM_MP_STATE_HALTED`) 被信号 + `immediate_exit = 1` 踢醒时的行为

**内核事实**:
1. 当启用内核态 LAPIC (`lapic_in_kernel(vcpu)`) 且 guest 执行 `HLT` 时:
   - `kvm_emulate_halt` (`linux/arch/x86/kvm/x86.c:8794-8802`) **先调用 `kvm_skip_emulated_instruction(vcpu)` 将 `RIP` 推进越过 `HLT` 指令**, 再由 `__kvm_emulate_halt` (`8767-8786` 行) 将 `vcpu->arch.mp_state` 设为 `KVM_MP_STATE_HALTED` (除非当下已有待处理中断/事件) 并返回 `1`.
   - `vcpu_run` 循环 (`x86.c:8731-8735`) 见 `!kvm_vcpu_running(vcpu)` 调用 `vcpu_block(vcpu)` (`8649-8714` 行), 将 LAPIC `hv_timer` 临时切到软件 `hrtimer` (`8661-8663` 行), 释放 `kvm->srcu`, 进入 `kvm_vcpu_halt(vcpu)` -> `kvm_vcpu_block(vcpu)` (`linux/virt/kvm/kvm_main.c:3718-3773, 3821-3891`) 以 `TASK_INTERRUPTIBLE` 睡眠.
2. 当 `VcpuKicker::kick()` 发送 `SIGRTMIN` 时:
   - 内核发现 `signal_pending(current)` 为真 (`kvm_main.c:3727`), 立刻跳出 `kvm_vcpu_block` 睡眠循环.
   - 回到 `vcpu_block` (`linux/arch/x86/kvm/x86.c:8675-8682`):
     ```c
     /*
      * If the vCPU is not runnable, a signal or another host event
      * of some kind is pending; service it without changing the
      * vCPU's activity state.
      */
     if (!kvm_arch_vcpu_runnable(vcpu))
         return 1;
     ```
     只要此时没有真正的 guest 唤醒事件 (外部中断、NMI、INIT、LAPIC 定时器到期等) 同时到达, `!kvm_arch_vcpu_runnable(vcpu)` 仍为真, **`vcpu_block` 在 `8681` 行提前返回 `1`, 跳过 `8700-8702` 行的 `kvm_set_mp_state(vcpu, KVM_MP_STATE_RUNNABLE)`, 因此 `vcpu->arch.mp_state` 严格保持 `KVM_MP_STATE_HALTED` 不变**! (反之若恰好同时有有效中断唤醒, 则合法转为 `KVM_MP_STATE_RUNNABLE`.)
   - 回到 `vcpu_run` (`x86.c:8755-8761`), `__xfer_to_guest_mode_work_pending()` 为真, 调用 `kvm_xfer_to_guest_mode_handle_work(vcpu)` (`linux/include/linux/kvm_host.h:2529-2544`), 将 `vcpu->run->exit_reason` 置为 `KVM_EXIT_INTR` 并令 `KVM_RUN` 返回 **`-EINTR`**.
   - 系统调用返回用户态边界上执行 `SIGRTMIN` handler 将 `immediate_exit` 置 `1` (随后被 `KvmVcpu::run` 的 `EINTR` 分支清回 `0`).
   - 因为此次退出直接收到了 `-EINTR` (无在途慢路径 I/O, `complete_userspace_io == NULL`), vCPU 已经一步静止到位; 此时 `KVM_GET_MP_STATE` 读出 `KVM_MP_STATE_HALTED`, `KVM_GET_REGS` 读出 `HLT` 下一条指令的 `RIP`. 后续无论是原地 `Resume` 重新调用 `KVM_RUN`, 还是快照冷恢复写入 `MP_STATE = HALTED` 后调用 `KVM_RUN`, `vcpu_run` 都会直接进入 `vcpu_block()` 继续休眠等待中断, 不会重复执行 `HLT`.

---

## 2. Q3: 时钟、内核态定时器、中断控制器冻结/恢复与 `KVM_GET_*` 副作用审计

### 2.1 `KVM_GET_CLOCK`、`KVM_SET_CLOCK` 各标志与 `KVM_KVMCLOCK_CTRL` 内核机制

**内核事实**:

1. **`KVM_GET_CLOCK` (`kvm_vm_ioctl_get_clock` -> `get_kvmclock`, `linux/arch/x86/kvm/x86.c:1676-1733, 4346-4355`)**:
   - **当 `ka->use_master_clock == true` 时** (宿主机使用 TSC clocksource、所有在线 vCPU 的 TSC 处于同一匹配代 `nr_vcpus_matched_tsc + 1 == online_vcpus`、未观测到 TSC 倒退、且 vCPU0 未使用旧版 `MSR_KVM_SYSTEM_TIME`, 见 `x86.c:1571-1585`):
     `__get_kvmclock_master_clock` 调用 `kvm_get_walltime_and_clockread(&ts, &data->host_tsc)` (`x86.c:1506-1517, 1687`), 从**同一次宿主机 `CLOCK_REALTIME` 快照**中原子取得宿主机墙钟与 `host_tsc`, 同时置位三个标志:
     - `KVM_CLOCK_TSC_STABLE`: 表示返回的 `data.clock` 是此刻所有 vCPU 通过各自 TSC 精确算出的同一 `kvmclock` 纳秒值 (`master_kernel_ns + kvmclock_offset + scale(host_tsc - master_cycle_now)`, `x86.c:1694-1714`).
     - `KVM_CLOCK_REALTIME`: `data.realtime` 填入此刻宿主机 `CLOCK_REALTIME` 纳秒值 (`x86.c:1690-1691`).
     - `KVM_CLOCK_HOST_TSC`: `data.host_tsc` 填入此刻宿主机物理 `RDTSC` 值 (`x86.c:1687, 1691`).
   - **当 `ka->use_master_clock == false` 时**:
     `data.flags = 0` (`realtime` 与 `host_tsc` 均为 `0`), `data.clock = get_kvmclock_base_ns() + ka->kvmclock_offset` (`CLOCK_MONOTONIC_RAW` / boot base 加上偏移, `x86.c:1727-1731`).

2. **`KVM_SET_CLOCK` (`kvm_vm_ioctl_set_clock`, `linux/arch/x86/kvm/x86.c:4357-4401`)**:
   - 入参 `data.flags` 允许携带 `KVM_CLOCK_VALID_FLAGS` (即 `TSC_STABLE`、`REALTIME`、`HOST_TSC` 均不报错, `x86.c:4370-4371`), **但内核只消费 `KVM_CLOCK_REALTIME`, 其余两个标志被完全忽略** (`x86.c:4367-4369`, `linux/Documentation/virt/kvm/api.rst:1115-1121`).
   - 执行步骤:
     1. 发起 `kvm_start_pvclock_update(kvm)` (向所有 vCPU 置 `KVM_REQ_MCLOCK_INPROGRESS` 阻止并发进入 guest, 并持 `tsc_write_lock` 与 `pvclock_sc` 写锁, `x86.c:1616-1633, 4374`), 然后调用 `pvclock_update_vm_gtod_copy(kvm)` 刷新 `master_kernel_ns`、`master_cycle_now` 及 `use_master_clock` (`x86.c:4375`).
     2. **若传入了 `KVM_CLOCK_REALTIME`** (`x86.c:4384-4392`): 读取当前宿主机 `now_real_ns = ktime_get_real_ns()`, 若 `now_real_ns > data.realtime`, 则执行 **`data.clock += now_real_ns - data.realtime`**, 把暂停/迁移期间流逝的宿主机墙钟时间加进 `kvmclock`!
        - **关键推论**: 在 `Paused -> Running` (或本地冷恢复希望冻结暂停时长、避免 guest 单调时钟突发跳变) 时, 调用 `KVM_SET_CLOCK` **必须清除 `data.flags` 中的 `KVM_CLOCK_REALTIME` 位** (这与 `/code/dragonball-evolved/docs/drafts/snapshot.md:44` 完全吻合; 反之若保留该位, `kvmclock` 会直接前跳整个暂停时长!).
     3. 计算 `ka->kvmclock_offset = data.clock - (ka->use_master_clock ? ka->master_kernel_ns : get_kvmclock_base_ns())` (`x86.c:4394-4398`), 并在 `kvm_end_pvclock_update` 中向所有 vCPU 置 `KVM_REQ_CLOCK_UPDATE` (`x86.c:1643-1644`).

3. **`KVM_KVMCLOCK_CTRL` (`kvm_set_guest_paused`, `linux/arch/x86/kvm/x86.c:3261-3268, 3746-3749`)**:
   - **重要边界**: 若该 vCPU 尚未激活 `kvmclock` (`!vcpu->arch.pv_time.active`, 例如 guest 处于早期引导阶段、未启用 `kvmclock`、或刚执行 `ResetVm`), **`KVM_KVMCLOCK_CTRL` 会直接返回 `-EINVAL`!** 因此 VMM 调用 `KVM_KVMCLOCK_CTRL` 时**必须将 `-EINVAL` 视为合法无操作忽略**, 不可当作致命错误!
   - 当 `pv_time.active == true` 时, 它仅置 `vcpu->arch.pvclock_set_guest_stopped_request = true` 并置 `KVM_REQ_CLOCK_UPDATE` (`x86.c:3265-3266`). 在该 vCPU 下次进入 `vcpu_enter_guest` 处理 `KVM_REQ_CLOCK_UPDATE` -> `kvm_guest_time_update` (`x86.c:1909-1915`) 时, 内核将 `PVCLOCK_GUEST_STOPPED` (bit 1) 写入 guest 内存中的 `pvclock_vcpu_time_info.flags` (且 `kvm_setup_guest_pvclock` 在后续更新中会保留 guest 尚未清零的 `PVCLOCK_GUEST_STOPPED` 位, 见 `x86.c:1776-1777`), 供 guest Linux softlockup watchdog 识别并重置喂狗时间戳.

---

### 2.2 vCPU 停靠用户态数秒期间内核态 LAPIC Timer 与 `PIT2` 的行为及快照边界

#### A. 内核态 LAPIC Timer (`linux/arch/x86/kvm/lapic.c`)

**内核事实**:
1. **底层双后端差异 (`hv_timer` vs `sw_timer` `hrtimer`)**:
   - **VMX Preemption Timer (`hv_timer_in_use == true`, `lapic.c:2279-2319`, `linux/arch/x86/kvm/vmx/vmx.c:8282-8306`)**: 启用时已取消软件 `hrtimer` (`lapic.c:2296`). `kvm_lapic_switch_to_sw_timer` **只在内核态 `vcpu_block` 睡眠期间调用 (`x86.c:8663`), 退回用户态前又切回 `hv_timer` (`x86.c:8673`)**. 因此当 vCPU 停靠在用户态时, 若处于 `hv_timer` 模式, 宿主机后台**没有 `hrtimer` 在跑**; 等下次进入 `KVM_RUN` (或跨物理核 `vcpu_load` 触发 `kvm_lapic_restart_hv_timer`, `x86.c:2604-2605`) 时发现期限已过, 立即触发一次到期.
   - **软件 `hrtimer` (`CLOCK_MONOTONIC`, `HRTIMER_MODE_ABS_HARD`, `lapic.c:3096-3109, 3139-3140`)**: 在 AMD SVM、或超时跨度超出 32 位 preemption timer、或禁用 `hv_timer` 时使用. **vCPU 停靠用户态期间该 `hrtimer` 不会暂停, 到期时会在宿主机硬中断上下文执行 `apic_timer_fn`!**
2. **三种客户机模式在停靠期间与恢复/快照时的精确行为**:
   - **共同点 (延迟注入机制)**: `apic_timer_fn` 到期调用 `apic_timer_expired(apic, true)` (`lapic.c:2053-2089`). 当 vCPU 不在 guest 态时, 它**不会直接改写 `APIC_IRR`**, 而是仅将 `apic->lapic_timer.pending` 置为 `1` (已有 `pending > 0` 则直接返回不累加, `2058-2059, 2085` 行), 真正注入 `APIC_IRR` 推迟到下次 `vcpu_run` 内的 `kvm_inject_pending_timer_irqs` (`x86.c:8744-8745`, `lapic.c:2040-2051, 3203-3211`).
   - **`Periodic` 模式 (绝无定时器风暴)**: 在 `advance_periodic_target_expiration` (`lapic.c:2204-2241`, 特别是 `2221-2231` 行注释与代码) 中, 若 `target_expiration < now`, 内核强制将其钳位到 `now` (`if (ktime_before(ktimer->target_expiration, now)) ktimer->target_expiration = now;`), 且 `pending` 最多为 `1`. 因此**无论暂停多久, 原地 `Resume` 最多只投递 1 次周期中断, 绝不会补发积压中断产生风暴**!
   - **`TSC_DEADLINE` 模式**:
     - **关键**: 若暂停期间只冻结 `kvmclock` 而不保存/恢复各核 `TSC`, 物理 `RDTSC` 在暂停数秒间仍在飞速前进 (`guest_tsc = scale(rdtsc()) + l1_tsc_offset`), 原地 `Resume` 时近期 deadline 会立即到期 (单次), 而远期 deadline 会提前数秒触发!
     - **快照一致性**: 即使 `apic_timer_fn` 在用户态停靠期间已触发 (`pending == 1`, 尚未进 `APIC_IRR`), `ktimer->tscdeadline` **只有在 `kvm_apic_inject_pending_timer_irqs` 真正注入 `IRR` 时才清零 (`lapic.c:2045-2046`)**. 因此 `KVM_GET_MSRS(MSR_IA32_TSC_DEADLINE)` 仍能读出非零 `tscdeadline`, 冷恢复写入 `MSR_IA32_TSC` 与 `MSR_IA32_TSC_DEADLINE` 后若 `tscdeadline <= guest_tsc` 会立即补触发 (`lapic.c:2113-2119`), **不会丢中断**.
   - **`One-shot` (`APIC_LVT_TIMER_ONESHOT`) 模式的内核固有快照歧义**:
     - `struct kvm_lapic_state` 中没有 `lapic_timer.pending` 字段. 当 `apic_timer_fn` 在停靠期间到期 (`pending == 1`, 未进 `IRR`) 时, `KVM_GET_LAPIC` (`lapic.c:3310` -> `1667-1685`) 算出剩余时间 `APIC_TMCCT = 0`, 而 `APIC_TMICT` 仍为初始非零计数值.
     - 为防止迁移丢失这种已到期未注入的 one-shot 定时器, `KVM_SET_LAPIC` -> `__start_apic_timer(apic, APIC_TMCCT)` -> `set_target_expiration` (`lapic.c:2161-2201, 3342`) 只要看到 `APIC_TMICT > 0` 且 `APIC_TMCCT == 0`, 就会设 `deadline = 0` (`target_expiration = now`), **立即触发一次定时器到期**!
     - **副作用**: 如果 guest 很久以前用过一次 one-shot LAPIC timer、早已处理完中断且从未手动向 `APIC_TMICT` 写 `0`, `KVM_GET_LAPIC` 同样是 `APIC_TMICT > 0, APIC_TMCCT == 0`, 冷恢复执行 `KVM_SET_LAPIC` 时内核会**多触发 1 次虚假的 one-shot LAPIC timer 中断** (这是 Linux KVM UAPI 结构限制下的既有设计折中).

#### B. 内核态 `PIT2` (`linux/arch/x86/kvm/i8254.c`)

**内核事实 (存在两处极易踩坑的严重隐患!)**:
`KVM_CREATE_PIT2` 会创建宿主机 `CLOCK_MONOTONIC` `hrtimer` (`&pit_state.timer`)、内核线程 `kvm-pit/<pid>`、并默认开启 `reinject = true` (`i8254.c:753-770`). **vCPU 停靠用户态期间, `PIT2` 的 `hrtimer` 与 `kvm-pit/<pid>` 内核线程完全不会停止!**

1. **隐患 1: 停靠期间后台异步篡改 IRQChip/LAPIC + 原地 `Resume` 的 Periodic 积压中断风暴**:
   - 在周期模式 (mode 2 / 3) 下, 停靠期间每次 `pit_timer_fn` (`i8254.c:268-283`) 到期都会执行 `atomic_inc(&ps->pending)` (`274` 行) 并向 `kvm-pit/<pid>` 投递 `pit_do_work` (`240-266` 行).
   - **破坏 `Paused` 静止性**: 当停靠前 `irq_ack == 1` 时, 停靠期间到来的**第 1 个 tick** 会在 `pit_do_work` (`248-265` 行) 中调用 `kvm_set_irq(kvm, KVM_PIT_IRQ_SOURCE_ID, 0, 1, false)` -> `0` (若 `reinject == false` 则**每个 tick** 都会调!), **在所有 vCPU 与用户态 Worker 均已停靠的情况下, 由内核后台线程并发改写 PIC `irr`、IOAPIC `irr` 与目标 vCPU LAPIC `IRR` (以及 LVT0 NMI watchdog)**! 若此事发生在 Stage 2 采样 `KVM_GET_IRQCHIP` 与 `KVM_GET_LAPIC` 之间, 快照中断状态会出现跨芯片不一致!
   - **原地 `Resume` 风暴**: 在停靠数秒期间 (例如 1000 Hz 停 5 秒), `ps->pending` 会无上限累加到 `5000`! 若原地 `Paused -> Running` 不重置 `PIT2` (或不调 `KVM_SET_PIT2`), 恢复后 guest 每次 EOI GSI 0 触发 `kvm_pit_ack_irq` (`i8254.c:203-216`), `atomic_dec_if_positive(&ps->pending) > 0` 就会立刻排队下一次 `pit_do_work`, 向 guest 连续倾泻 5000 次背靠背的 IRQ 0 风暴! (调用 `KVM_SET_PIT2` 会经 `create_pit_timer` -> `kvm_pit_reset_reinject` 将 `ps->pending` 清零, 见 `i8254.c:285-289, 342`.)

2. **隐患 2: `KVM_GET_PIT2` -> `KVM_SET_PIT2` 彻底丢失 One-shot 已完成状态并伪造中断**:
   - `kvm_vm_ioctl_get_pit2` (`i8254.c:677-686`) 仅仅 `memcpy` 了 `pit_state.channels[0..2]` (其中 `c->count` 是初始装载值而非剩余值, `count_load_time` 是宿主机历史 `ktime_t`) 和 `pit_state.flags`. **`struct kvm_pit_state2` 完全不记录通道 0 的 one-shot `hrtimer` 是否早已到期停止 (`HRTIMER_NORESTART`)!**
   - 在无 HPET 的微虚拟机 (如本项目与 Firecracker, `KVM_PIT_FLAGS_HPET_LEGACY` 位恒为 `0`) 中, Linux guest 启动早期用完 PIT 后切向 `lapic`/`kvm-clock` 时, 会把 PIT 通道 0 切到 **mode 0 (one-shot / interrupt on terminal count)** 以关停周期中断, 随后该单次计数在几毫秒内到期停止, 此后整机运行期 `channels[0].mode` 一直保持 `0`!
   - 然而当调用 `KVM_SET_PIT2` (`i8254.c:688-708`) 时, 因为 `cur_legacy == 0` (`start == 0`), `kvm_pit_load_count` -> `pit_load_count` (`i8254.c:387-393`) 看到 `mode` 为 `0`、`1` 或 `4`, **无条件调用 `create_pit_timer(pit, val, 0)` 重新启动一个完整 `count` 周期的新 `hrtimer`**, 导致恢复后平白无故向 guest 注入一次虚假的 GSI 0 中断!

---

### 2.3 `KVM_GET_*` 副作用逐一审计 (原地 `Paused -> Running` 不调用 `KVM_SET_*` 场景)

**内核事实**:

| Ioctl | 内核实现位置 | 是否修改内核状态 (精确副作用) | 不调用 `KVM_SET_*` 直接原地 `Resume` 是否安全? | 对提取顺序 (Stage 2) 的约束 |
| :--- | :--- | :--- | :--- | :--- |
| `KVM_GET_CLOCK` | `linux/arch/x86/kvm/x86.c:1676-1733, 4346-4355` | **零修改** (仅读 `pvclock_sc` 与时钟快照) | 完全安全 | 无副作用约束 |
| `KVM_GET_PIT2` | `linux/arch/x86/kvm/i8254.c:677-686` | **零修改** (持 `pit_state.lock` 拷贝结构体; 不停 `hrtimer`, 不清 `pending`) | 调用本身安全, 但后台 `hrtimer` 仍在累加 `ps->pending` 并可能首次触发 `pit_do_work`! | 若 PIT 处于活跃周期态, 后台线程可能并发注入 GSI 0 |
| `KVM_GET_IRQCHIP` | `linux/arch/x86/kvm/irq.c:589-616`、`linux/arch/x86/kvm/ioapic.c:760-768` | **零修改** (自旋锁下 `memcpy`; IOAPIC 的 `state->irr &= ~ioapic->irr_delivered` 仅修改输出副本 `state`) | 完全安全 | 须在所有外部/PIT 中断源静默后采样 |
| `KVM_GET_MP_STATE` | `linux/arch/x86/kvm/x86.c:9086-9110` -> `lapic.c:3587-3635` | **有重大状态修改!** 内部调用 **`kvm_apic_accept_events(vcpu)`**: 若 `apic->pending_events` 中挂有 `KVM_APIC_INIT` 或 `KVM_APIC_SIPI`, 会**当场消费并清零该标志, 执行 `kvm_vcpu_reset(vcpu, true)` 或投递 `sipi_vector` 改写 `CS`/`RIP` 与 `mp_state`**! | 原地 `Resume` **安全** (因为下次 `KVM_RUN` 也会同样执行 `kvm_apic_accept_events`), 但绝非只读操作 | **必须在 `KVM_GET_REGS`、`KVM_GET_SREGS`、`KVM_GET_LAPIC`、`KVM_GET_VCPU_EVENTS` 之前最先调用!** 否则 `MP_STATE` 消化 INIT/SIPI 后会使先前读出的 `REGS`/`SREGS`/`LAPIC` 失效! (`snapshot.md:29` 将 `MP_STATE` 放首位完全正确!) |
| `KVM_GET_REGS` | `linux/arch/x86/kvm/regs.c:54-100` | 若 `complete_userspace_io` 已收敛 (`emulate_regs_need_sync_to_vcpu == false`), 仅惰性缓存 VMCS 寄存器, **无逻辑修改**; 若未收敛则强制刷回模拟器寄存器缓存并清标志 (`regs.c:56-66`) | 已完成 Stage 1 收敛的前提下完全安全 | 必须在 Stage 1 收敛完 `complete_userspace_io` 且调完 `KVM_GET_MP_STATE` 后调用 |
| `KVM_GET_SREGS` / `KVM_GET_SREGS2` | `linux/arch/x86/kvm/regs.c:469-548`、`x86.c:2951-2971` | 调用 **`kvm_handle_exception_payload_quirk(vcpu)`** (`regs.c:476`)! **若 VM 未开启 `KVM_CAP_EXCEPTION_PAYLOAD`**, 且当前有带 payload 的待注入 `#PF`/`#DB` (`ex->pending && ex->has_payload`), 会**提前把 payload 刷入 `CR2` / `DR6` 并清零 `ex->has_payload = false`**! 开启该 CAP 后**零逻辑修改** | 若未开 `KVM_CAP_EXCEPTION_PAYLOAD` 且待注入异常随后被取消/抢占, 提前改写 `CR2`/`DR6` 有架构瑕疵 (`x86.c:2960-2967`); **开启 `KVM_CAP_EXCEPTION_PAYLOAD` 后完全无副作用!** | **强烈建议在 `KvmVm::create` 阶段默认 `enable_cap(KVM_CAP_EXCEPTION_PAYLOAD)`** |
| `KVM_GET_VCPU_EVENTS` | `linux/arch/x86/kvm/x86.c:2973-3040` | **有 3 处修改**: (1) 调 `process_nmi(vcpu)` 将原子队列 `nmi_queued` 转入 `nmi_pending`; (2) 若有 `KVM_REQ_SMI` 则清请求并调 `process_smi(vcpu)` 置 `smi_pending`; (3) 调 `kvm_handle_exception_payload_quirk(vcpu)` (同上, 未开 CAP 时提前写 `CR2`/`DR6`) | 开启 `KVM_CAP_EXCEPTION_PAYLOAD` 后原地 `Resume` **完全安全** (`process_nmi`/`process_smi` 与下次 `vcpu_enter_guest` 幂等) | 若未开 `KVM_CAP_EXCEPTION_PAYLOAD`, 它会暗改 `CR2`/`DR6` (必须在 `GET_SREGS`/`GET_DEBUGREGS` 之前调); 开启该 CAP 后无此耦合 |
| `KVM_GET_LAPIC` | `linux/arch/x86/kvm/x86.c:2702-2711`、`lapic.c:3302-3313` | 调用 `sync_pir_to_irr(vcpu)` (`x86.c:2708`), 在 APICv 下将硬件 Posted Interrupt Descriptor (`PIR`) 原子合入软件 `APIC_IRR` 并清 `ON` 位; `APIC_TMCCT` 仅写入用户输出缓冲区 (`lapic.c:3310`) | 原地 `Resume` **完全安全** (`vcpu_enter_guest` 入口 `8379` 行同样执行 `sync_pir_to_irr`) | 须在 `KVM_GET_MP_STATE` 之后 |
| `KVM_GET_XSAVE2` | `linux/arch/x86/kvm/x86.c:3155-3179, 3673-3691` | **零修改** (只读拷贝 `guest_fpu` 与 `pkru`) | 完全安全 | 无 |
| `KVM_GET_MSRS` | `linux/arch/x86/kvm/msrs.c:1910-2216, 2242-2320` | 若包含 XSTATE 托管 MSR (如 CET `MSR_IA32_U_CET`/`PL0_SSP`), 临时 `kvm_load_guest_fpu` / `kvm_put_guest_fpu` (`msrs.c:2257-2265`), **不改变任何客户机架构值** | 完全安全 | 无 |

**跨线程调用所有 vCPU 级 `KVM_GET_*` 的公共 `vcpu_load` / `vcpu_put` 副作用**:
所有 vCPU ioctl 均包裹在 `vcpu_load(vcpu)` 与 `vcpu_put(vcpu)` 中 (`x86.c:3441, 3896`). 若由 `vmm-main` 在另一颗宿主机物理 CPU 上代调 `KVM_GET_*`, `kvm_arch_vcpu_load` (`linux/arch/x86/kvm/x86.c:2590-2624`) 检测到 `vcpu->cpu != cpu` 会跨核发送 IPI 迁移 VMCS、置 `KVM_REQ_MIGRATE_TIMER`、置 `KVM_REQ_STEAL_UPDATE`, 且若 `hv_timer_in_use` 为真会调用 `kvm_lapic_restart_hv_timer(vcpu)` (`2604-2605` 行) 提前结算已过期的 preemption timer! 因此 `/code/dragonball-evolved/docs/drafts/snapshot.md:29` 让**各已停靠 vCPU 线程在本地物理核自行提取 `FrozenVcpuState`** 的设计非常合理, 避免了跨核 VMCS IPI 迁移开销.

---

## 3. Q6 & Q7: `KVM_EXIT_SYSTEM_EVENT`、原地硬复位 (`ResetVm`) 内核约束与 vCPU 保存/恢复严格偏序

### 3.1 x86 KVM 何时产生 `KVM_EXIT_SYSTEM_EVENT` vs Triple-Fault `KVM_EXIT_SHUTDOWN`

**内核事实**:

1. **`KVM_EXIT_SYSTEM_EVENT` 在 x86 KVM 中的全部触发源 (共 4 种, 普通 Linux guest 默认一个都不会触发!)**:
   检索 `linux/arch/x86/kvm/` 与 `virt/kvm/` 全部代码:
   - **`KVM_SYSTEM_EVENT_SHUTDOWN` (1)**: **x86 KVM 内核中没有任何代码路径会产生 `KVM_SYSTEM_EVENT_SHUTDOWN`!** (x86 客户机正常关机完全依赖向 ACPI PM1a_CNT 端口/MMIO 或传统特殊端口发起 `KVM_EXIT_IO` / `KVM_EXIT_MMIO`, 由用户态 VMM 自行解析.)
   - **`KVM_SYSTEM_EVENT_RESET` (2)**: 仅在启用了 `CONFIG_KVM_HYPERV` 且向客户机暴露了 Hyper-V 特性时, 客户机写 MSR `HV_X64_MSR_RESET = 1` (`linux/arch/x86/kvm/hyperv.c:1489-1494`) 置 `KVM_REQ_HV_RESET`, 随后在 `vcpu_enter_guest` (`linux/arch/x86/kvm/x86.c:8263-8269`) 退出并报 `KVM_SYSTEM_EVENT_RESET`. (常规 x86 重启如 `0xcf9`、i8042 `0xfe`、ACPI `RESET_REG` 均表现为普通的 `KVM_EXIT_IO` / `KVM_EXIT_MMIO`.)
   - **`KVM_SYSTEM_EVENT_CRASH` (3)**: 仅在 Hyper-V 模拟下客户机写 MSR `HV_X64_MSR_CRASH_CTL` 且置 `HV_CRASH_CTL_CRASH_NOTIFY` 位 (`hyperv.c:1473-1488`) 置 `KVM_REQ_HV_CRASH`, 在 `vcpu_enter_guest` (`x86.c:8256-8262`) 报 `KVM_SYSTEM_EVENT_CRASH` (`ndata = 0`).
   - **机密计算专用事件**: AMD SEV-ES/SNP GHCB 终止请求产生 `KVM_SYSTEM_EVENT_SEV_TERM` (6) (`linux/arch/x86/kvm/svm/sev.c:4530-4531, 4695-4696`); Intel TDX `TDVMCALL_REPORT_FATAL_ERROR` 产生 `KVM_SYSTEM_EVENT_TDX_FATAL` (7) (`linux/arch/x86/kvm/vmx/tdx.c:1322-1324`).

2. **Triple Fault -> `KVM_EXIT_SHUTDOWN`**:
   - 硬件 VM-Exit 捕获的三重故障: Intel VMX `handle_triple_fault` (`linux/arch/x86/kvm/vmx/vmx.c:5589-5594`)、AMD SVM `shutdown_interception` (`linux/arch/x86/kvm/svm/svm.c:2215-2250`)、以及 TDX (`vmx/tdx.c:2139`).
   - 软件模拟触发的 `KVM_REQ_TRIPLE_FAULT` (如双重故障递交期间再遇异常 `x86.c:509, 7575`、实模式/模拟器无效 IDT `x86.c:5812`、不可恢复 MCE `x86.c:2912`、RSM 失败 `smm.c:275` 等), 在 L1 下由 `vcpu_enter_guest` (`linux/arch/x86/kvm/x86.c:8210-8220`) 统一转为 `vcpu->run->exit_reason = KVM_EXIT_SHUTDOWN`. (若用户态开启了 `KVM_CAP_X86_TRIPLE_FAULT_EVENT`, `KVM_REQ_TRIPLE_FAULT` 还可通过 `KVM_GET_VCPU_EVENTS` / `KVM_SET_VCPU_EVENTS` 保存与注入, 见 `x86.c:3036-3039, 3141-3148, 4084`.)
   - **对 `ErrorHeld` 排障的重要厂商差异**: Intel VMX 的 `handle_triple_fault` 保留故障瞬间的全部寄存器原样不动; **但 AMD SVM 的 `shutdown_interception` (`svm.c:2227-2246`) 因为硬件在 SHUTDOWN intercept 后使 VMCB save area 处于未定义态, 会当场调用 `kvm_vcpu_reset(vcpu, true)` 将该核寄存器重置为 INIT 态 (`RIP = 0xfff0`) 后才向用户态返回 `KVM_EXIT_SHUTDOWN`!**

---

### 3.2 原地硬复位 (`ResetVm`) 的内核约束与 `VmFd` / `VcpuFd` 手工清理清单

**内核事实**:
核查 `linux/virt/kvm/kvm_main.c:4550-4760, 5262-5510` 与 `linux/arch/x86/kvm/x86.c:3427-3898, 4416-4730`: **x86 KVM 既没有 VM 级 reset ioctl, 也没有 vCPU 级 reset ioctl** (`kvm_vcpu_reset` 仅供内核内部使用); 且 `KVM_CREATE_IRQCHIP` (`x86.c:4461-4463`) 与 `KVM_CREATE_PIT2` (`x86.c:4512-4514`) 均不可重复调用 (`-EEXIST`), 也不可销毁重建.

因此若复用同一 `VmFd` + `VcpuFd` 实现原地 `ResetVm`, 用户态**必须按序手工复位以下全部内核状态** (漏掉任一项都会导致幽灵中断或内核写坏新引导的客户机内存):

#### A. 前置静止步
1. **排空所有 vCPU 的 `complete_userspace_io`**: `vcpu->arch.complete_userspace_io`、`vcpu->mmio_needed` 与 `vcpu->arch.pio.count` **不会被任何 `KVM_SET_*` ioctl 清除** (`x86.c:9052-9061`). 必须先走完 Stage 1 (`immediate_exit = 1` + `KVM_RUN` 直至返回 `-EINTR`), 否则复位后首次 `KVM_RUN` 会执行残留的 `cui(vcpu)` 覆写新装入的 `RIP`/`RAX`/RAM!
2. **停靠全部设备 Worker 与宿主端点**, 确保无并发 `irqfd` / `KVM_IRQ_LINE` 注入.

#### B. `VmFd` 内核状态手工复位清单
1. **注销所有动态 `ioeventfd` 与 `irqfd`**:
   - 对全部已注册 `ioeventfd` 调用 `KVM_IOEVENTFD` (`KVM_IOEVENTFD_FLAG_DEASSIGN`, `linux/virt/kvm/eventfd.c:926-960`);
   - 对全部已注册 `irqfd` 调用 `KVM_IRQFD` (`KVM_IRQFD_FLAG_DEASSIGN`, `eventfd.c:590-605`; 注: resample `irqfd` 解绑时内核会自动拉低 `KVM_IRQFD_RESAMPLE_IRQ_SOURCE_ID` 线电平并排空 eventfd 计数, 见 `eventfd.c:109-110, 137`).
2. **拉低所有曾通过 `KVM_IRQ_LINE` 拉高的用户态 GSI 电平 (极易遗漏!)**:
   - 检查 `linux/arch/x86/kvm/irq.h:51-62` 与 `linux/arch/x86/kvm/ioapic.h:71-86`: **`pic->irq_states[16]` 与 `ioapic->irq_states[24]` 位于 UAPI `kvm_pic_state` / `kvm_ioapic_state` 结构体之外, `KVM_SET_IRQCHIP` 不会清零它们!** 若串口等设备曾通过 `KVM_IRQ_LINE(..., level = 1)` 置位了 `KVM_USERSPACE_IRQ_SOURCE_ID` (bit 0), 必须在 `KVM_SET_IRQCHIP` **之前**显式调用 `KVM_IRQ_LINE(..., level = 0)` 清零!
3. **重置内核态 8259A PIC 与 IOAPIC (`KVM_SET_IRQCHIP` x 3)**:
   - 对照 `kvm_pic_init` (`linux/arch/x86/kvm/i8259.c:596-599`) 与 `kvm_ioapic_reset` (`linux/arch/x86/kvm/ioapic.c:697-711`):
     - `KVM_IRQCHIP_PIC_MASTER`: `elcr_mask = 0xf8`, 其余全 `0`;
     - `KVM_IRQCHIP_PIC_SLAVE`: `elcr_mask = 0xde`, 其余全 `0`;
     - `KVM_IRQCHIP_IOAPIC`: `base_address = 0xfec00000`, `ioregsel = 0`, `id = 0`, `irr = 0`, 24 项 `redirtbl[i].fields.mask = 1` (其余位 `0`).
4. **重置并停表内核态 `PIT2` (`KVM_SET_PIT2`)**:
   - 对照 `kvm_pit_reset` (`linux/arch/x86/kvm/i8254.c:628-642`): 传入 `flags = 0`, 且三路通道 `channels[0..2]` 设 **`mode = 0xff`**、`gate = (i != 2 ? 1 : 0)`、`count = 0` (内核转为 `0x10000`). **关键点: 只有 `mode = 0xff` (不在 `0..4` 内) 才会使 `pit_load_count` (`i8254.c:398-400`) 走 `default: destroy_pit_timer(pit)` 彻底取消宿主机后台 `hrtimer`、flush `kvm-pit/<pid>` 在途工作并清零 `pending = 0, irq_ack = 1`!** 若误传 `mode = 0`, 内核反而会启动一个新 one-shot `hrtimer`!
5. **恢复默认 GSI 路由表 (`KVM_SET_GSI_ROUTING`)**:
   - 单次调用 `KVM_SET_GSI_ROUTING` 覆盖掉运行期动态绑定的 MSI/MSI-X 路由, 恢复 PIC 0..15 + IOAPIC 0..23 默认路由 (`irq.c:556-587`, `virt/kvm/irqchip.c:168-237`).
6. **归零 VM `kvmclock` (`KVM_SET_CLOCK`)**:
   - 传入 `kvm_clock_data { clock: 0, flags: 0, .. }` (`x86.c:4357-4401`), 将 `ka->kvmclock_offset` 重置为当前起点.
7. **Memslot / 客户机物理内存清理**:
   - 移除或重置热插拔动态 memslot, 清零/重装客户机 RAM、内核镜像、cmdline 与 PVH 引导结构.

#### C. `VcpuFd` 内核状态手工复位清单
1. **`CPUID2` 与不可变特性 MSR 的内核铁律 (`kvm_can_set_cpuid_and_feature_msrs`)**:
   - 见 `linux/arch/x86/kvm/x86.h:128-131`、`linux/arch/x86/kvm/cpuid.c:527-546`、`linux/arch/x86/kvm/msrs.c:2222-2233`: 一旦某 `VcpuFd` 进入过一次 guest (`vcpu->arch.last_vmentry_cpu != -1`), **KVM 严禁修改其 CPUID 或不可变特性 MSR** (`KVM_SET_CPUID2` 仅在传入与当前完全相等的表项时返回 `0`, 否则返回 `-EINVAL`). 原地 `ResetVm` 规格不变, 因此无需重设 `CPUID2` (或传相同表项).
2. **极其关键 -- 显式写 `0` 关闭全部 KVM 半虚拟化客户机内存写指针 MSR**:
   - 上一轮客户机 Linux 内核运行期会激活 `MSR_KVM_SYSTEM_TIME_NEW` (`vcpu->arch.pv_time` 持续往旧 GPA 写 `pvclock`, `msrs.c:1291-1295`)、`MSR_KVM_STEAL_TIME` (`vcpu->arch.st` 在每次 `vcpu_put`/`KVM_RUN` 往旧 GPA 写 steal time, `x86.c:2059-2100, 2667-2670`)、`MSR_KVM_ASYNC_PF_EN`、`MSR_KVM_PV_EOI_EN` (`lapic.c:3446` 进 guest 前往旧 GPA 写 `u8`) 以及 `MSR_KVM_WALL_CLOCK_NEW` (`msrs.c:1666-1672`).
   - **如果 `ResetVm` 重装了新内核到 RAM 却忘记在 `KVM_SET_MSRS` 中把上述 PV MSR 全部写 `0`, KVM 会在首次 `vcpu_put` / `KVM_RUN` 时静默篡改新内核镜像所在物理页的数据!** (若曾用过 `KVM_SET_VAPIC_ADDR`, 也须传 `vapic_addr = 0` 关闭.)
3. **按第 3.3 节严格偏序重置全部架构与中断状态**:
   - `KVM_SET_REGS` (BSP 设为 PVH / 初始入口 GPRs、`RFLAGS = 0x2`; AP 全清零、`RIP = 0xfff0`; 同时自动清掉残留 `exception.pending`);
   - `KVM_SET_SREGS` (PVH 32 位平坦保护模式或实模式初始段、`CR0`/`CR2=0`/`CR3=0`/`CR4=0`/`CR8=0`/`EFER=0`, `apic_base = 0xfee00800 | (bsp ? 0x100 : 0)`);
   - `KVM_SET_MP_STATE` (BSP 设 `KVM_MP_STATE_RUNNABLE`, **AP 必须设 `KVM_MP_STATE_UNINITIALIZED`** 以等待 BSP 发 INIT-SIPI, 见 `x86.c:9450-9453`; 同时该调用会自动调用 `clear_hlt` 清除 VMX 粘滞的硬件 `GUEST_ACTIVITY_STATE=HLT`, 见 `x86.c:9148-9159`!);
   - `KVM_SET_XSAVE` (初始 FPU/XSAVE 态: `fcw = 0x37f`, `mxcsr = 0x1f80`)、`KVM_SET_XCRS` (`XCR0 = 1`, `x86.c:9698`)、`KVM_SET_DEBUGREGS` (`db = [0; 4]`, `dr6 = 0xffff0ff0`, `dr7 = 0x400`, `x86.c:9668-9672`);
   - `KVM_SET_LAPIC` (初始 LAPIC 寄存器页: 所有 LVT 置 `APIC_LVT_MASKED = 0x10000` [BSP 的 `LVT0` 置 `0x700` ExtINT, 见 `lapic.c:2999-3005`], `DFR = 0xffffffff`, `SPIV = 0xff`, `TPR/TMICT/TMCCT/TDCR/ESR/ICR/IRR/ISR/TMR = 0` -- 此调用自动 `cancel_apic_timer` 并清零 `lapic_timer.pending`, 见 `lapic.c:3337, 3342`);
   - `KVM_SET_MSRS` (`MSR_IA32_TSC = 0` 重新对齐多核 TSC 零点、`MSR_IA32_TSC_ADJUST = 0`、`MSR_IA32_TSC_DEADLINE = 0`、`MSR_IA32_CR_PAT = 0x0007040600070406`、系统调用/扩展特性 MSR 清零、全部 KVM PV MSR 清零、`MSR_KVM_POLL_CONTROL = 1`);
   - `KVM_SET_VCPU_EVENTS` (传入全零事件结构并置位 `VALID_NMI_PENDING`、`VALID_SHADOW`、`VALID_SIPI_VECTOR` [及已启用 CAP 对应的 `VALID_PAYLOAD` / `VALID_TRIPLE_FAULT`], 彻底清空 `nmi_queued`/`nmi_pending`/`nmi_injected`/`nmi_masked`、中断阴影、已注入软硬中断/异常、`sipi_vector` 与 `KVM_REQ_TRIPLE_FAULT`, 见 `x86.c:3079-3151`).

---

### 3.3 `arch/x86/kvm/` 中 `KVM_SET_*` 恢复顺序的精确依赖验证 (对照 `docs/kvm-boot-ordering.md` 与 `docs/drafts/snapshot.md`)

**内核事实 (逐对源码级硬依赖)**:

1. **`KVM_SET_TSC_KHZ` 必须早于 `KVM_SET_LAPIC` 与 `KVM_SET_MSRS` (`MSR_IA32_TSC` 及 `MSR_IA32_TSC_DEADLINE`)**:
   - 若在 `created_vcpus == 0` 阶段对 `VmFd` 调用 `KVM_SET_TSC_KHZ` (`x86.c:4691-4711`), 后续创建的每个 vCPU 在 `kvm_arch_vcpu_create` (`x86.c:9513`) 自动继承 `virtual_tsc_khz` 与 `l1_tsc_scaling_ratio` (最优路径, 与 `docs/kvm-boot-ordering.md:136` 一致).
   - 若对 `VcpuFd` 调用 `KVM_SET_TSC_KHZ` (`x86.c:1059-1091, 3720-3741`), 它只改写 `virtual_tsc_khz` 与 `l1_tsc_scaling_ratio` 而**不会重算 `l1_tsc_offset`**! 若放在 `MSR_IA32_TSC` 之后调用, 会直接算错 guest TSC; 若放在 `KVM_SET_LAPIC` / `MSR_IA32_TSC_DEADLINE` 之后调用, 定时器换算周期 (`lapic.c:2098, 2198`) 会使用错误的旧频率!

2. **`KVM_SET_CPUID2` 必须在所有其他单核状态写入之前 (最先)**:
   - `kvm_vcpu_after_set_cpuid` (`linux/arch/x86/kvm/cpuid.c:377-471`) 计算并写入:
     - `vcpu->arch.maxphyaddr`、`reserved_gpa_bits`、`cr4_guest_rsvd_bits` 及 `X86_FEATURE_X2APIC` -> 决定 **`KVM_SET_SREGS`** 中 `CR3`、`CR4`、`EFER` 与 `sregs.apic_base` (`lapic.c:2857-2861`, `regs.c:550-575`) 的合法性校验!
     - `vcpu->arch.guest_supported_xcr0` -> 决定 **`KVM_SET_XCRS`** (`x86.c:718-720`) 是否拒绝 AVX/AVX-512/PKRU/AMX 位!
     - `apic->lapic_timer.timer_mode_mask` (`cpuid.c:435-439`) -> 若未先设含 `TSC_DEADLINE_TIMER` 的 CPUID, **`KVM_SET_LAPIC`** (`lapic.c:1910-1911, 3339`) 会把 `APIC_LVTT` 中的 `TSC_DEADLINE` 模式位直接掩掉变成 `ONESHOT`!
     - `guest_supported_xss`、`pv_cpuid.features`、`cpu_caps` -> 决定 **`KVM_SET_MSRS`** 中 `MSR_IA32_XSS`、`ARCH_CAPABILITIES`、`PERF_CAPABILITIES`、`XFD` 及所有 `MSR_KVM_*` 的准入!

3. **`KVM_SET_REGS` 必须早于 `KVM_SET_VCPU_EVENTS` (且宜早于 `KVM_SET_SREGS`)**:
   - `__set_regs` (`linux/arch/x86/kvm/regs.c:129-130`) **无条件清零 `vcpu->arch.exception.pending = false` 与 `exception_vmexit.pending = false`**! 若在 `KVM_SET_VCPU_EVENTS` 之后调用会抹掉待注入异常.
   - 同时 `__set_sregs_common` (`regs.c:636`) 会读取 `kvm_rip_read(vcpu) == 0xfff0`, 故先 `SET_REGS` 再 `SET_SREGS` 最自然.

4. **`KVM_SET_SREGS` (或 `KVM_SET_SREGS2`) 必须早于 `KVM_SET_LAPIC` 与 `KVM_SET_VCPU_EVENTS`, 且存在一个与 `KVM_SET_MP_STATE` 的隐藏耦合**:
   - **早于 `KVM_SET_LAPIC`**: `__set_sregs_common` 调用 `kvm_apic_set_base(vcpu, sregs->apic_base, true)` (`regs.c:586` -> `lapic.c:2801-2872`). 若 guest 处于 x2APIC 模式, 必须先由 `SET_SREGS` 置上 `X2APIC_ENABLE`, 随后 `KVM_SET_LAPIC` 中的 `kvm_apic_state_fixup` (`lapic.c:3250-3300`) 才会按 x2APIC 规则恢复 `APIC_ID`、`APIC_LDR` 与 64 位 `APIC_ICR`; 反之若先调 `SET_LAPIC` 后调 `SET_SREGS`, `__kvm_apic_set_base` (`lapic.c:2827-2832`) 会在切换 x2APIC 位时覆盖掉 `APIC_ID` 和 `APIC_LDR`, 且 `regs.c:633` 的 `kvm_set_cr8` 也会改写 `APIC_TASKPRI`!
   - **早于 `KVM_SET_VCPU_EVENTS`**: `KVM_SET_SREGS` (`regs.c:658-666`) 会根据 `sregs->interrupt_bitmap` 调用 `kvm_queue_interrupt` 改写 `vcpu->arch.interrupt`, 必须由随后的 `KVM_SET_VCPU_EVENTS` (`x86.c:3091-3093`) 写入权威中断注入状态 (注: 新接口 `KVM_SET_SREGS2` 已移除 `interrupt_bitmap` 副作用并支持精确恢复 PAE `pdptrs`, 见 `regs.c:685-718`).
   - **与 `KVM_SET_MP_STATE` 的隐藏边界 (`regs.c:635-640`)**: `__set_sregs_common` 若发现 BSP 处于实模式且 `CS:RIP == 0xf000:0xfff0`, 会强制执行 `kvm_set_mp_state(vcpu, KVM_MP_STATE_RUNNABLE)`! 因此把 **`KVM_SET_MP_STATE` 放在 `KVM_SET_SREGS` 之后、`KVM_SET_VCPU_EVENTS` 之前** 比放在 `KVM_SET_REGS` 之前更严密 (彻底避免 `0xf000:0xfff0` 处 `HALTED` 状态被 `SET_SREGS` 意外唤醒).

5. **`KVM_SET_XSAVE`、`KVM_SET_XCRS`、`KVM_SET_DEBUGREGS` 须在 `KVM_SET_CPUID2` 之后、`KVM_SET_MSRS` 之前**:
   - `KVM_SET_XSAVE` (`x86.c:3188-3207`) 与 `KVM_SET_XCRS` (`x86.c:3228-3253`) 之间无顺序冲突, 但 **`KVM_SET_XSAVE` 应早于 `KVM_SET_MSRS`**, 因为 `KVM_SET_MSRS` 中的 `MSR_IA32_XFD` (`msrs.c:1825-1834`) 与 CET XSTATE 托管 MSR (`msrs.c:1846-1849, 2257-2265`) 会直接读写 `guest_fpu` 的 XSTATE 组件.

6. **`KVM_SET_LAPIC`、`KVM_SET_MSRS` (`MSR_IA32_TSC` 与 `MSR_IA32_TSC_DEADLINE`)、多核 TSC 对齐与 `KVM_SET_CLOCK` 之间的四重耦合 (含对现有草稿的两处重要修正!)**:
   - **硬约束 A (`KVM_SET_LAPIC` 必须早于 `MSR_IA32_TSC_DEADLINE`)**: `kvm_set_lapic_tscdeadline_msr` (`linux/arch/x86/kvm/lapic.c:2749-2759`) 首行检查 `if (!kvm_apic_present(vcpu) || !apic_lvtt_tscdeadline(apic)) return;`. 若未先调 `KVM_SET_LAPIC` 把 `APIC_LVTT` 设为 `TSC_DEADLINE` 模式, 写 `MSR_IA32_TSC_DEADLINE` 会被**静默丢弃且不报错**! 反过来若先写 `TSC_DEADLINE` 再调 `KVM_SET_LAPIC`, `apic_update_lvtt` (`lapic.c:1919`) 在模式切换时也会把 `tscdeadline` 清零!
   - **硬约束 B (`MSR_IA32_TSC` 及多核 `KVM_VCPU_TSC_OFFSET` 对齐必须早于 `MSR_IA32_TSC_DEADLINE`) -- 修正点 1**:
     `kvm_set_lapic_tscdeadline_msr` -> `start_sw_tscdeadline` (`lapic.c:2108-2119`) 在写 MSR **当场**读取当前 `guest_tsc = kvm_read_l1_tsc(vcpu, rdtsc())`, 将 `(tscdeadline - guest_tsc)` 换算为宿主机 `CLOCK_MONOTONIC` 绝对到期时间启动 `hrtimer`; 而随后的 `MSR_IA32_TSC` (`kvm_synchronize_tsc`, `x86.c:1373-1439`) 与 `KVM_SET_DEVICE_ATTR(KVM_VCPU_TSC_CTRL, KVM_VCPU_TSC_OFFSET)` (`x86.c:3314-3337`) 修改 `l1_tsc_offset` 时**并不会重新计算已启动的 LAPIC `TSC_DEADLINE` 定时器**!
     因此: 不仅单核内 `MSR_IA32_TSC` 必须早于 `MSR_IA32_TSC_DEADLINE`, 在 SMP 多核快照恢复中, **应当先把所有 vCPU 的普通 MSR (含 `MSR_IA32_TSC`, 但剔除 `MSR_IA32_TSC_DEADLINE`) 写完并完成多核 `KVM_VCPU_TSC_OFFSET` 精确对齐之后, 再单独向各 vCPU 写入 `MSR_IA32_TSC_DEADLINE`**! (注: 内核默认 `KVM_GET_MSR_INDEX_LIST` 数组中 `MSR_IA32_TSC` 位于 `msrs.c:197`, `MSR_IA32_TSC_DEADLINE` 位于 `msrs.c:282`, 单核顺序天然正确, 但多核 `KVM_VCPU_TSC_OFFSET` 对齐若在 `MSR_IA32_TSC_DEADLINE` 之后执行仍会产生偏移误差.)
   - **硬约束 C (`KVM_SET_CLOCK` 必须早于 `MSR_KVM_WALL_CLOCK_NEW` / `MSR_KVM_WALL_CLOCK`) -- 修正点 2 (重大发现!)**:
     核查 `linux/arch/x86/kvm/msrs.c:1242-1273, 1666-1679` (`kvm_write_wall_clock`): 当 `KVM_SET_MSRS` 写入非零 `MSR_KVM_WALL_CLOCK_NEW` 时, 内核会**在 `KVM_SET_MSRS` 内同步调用 `kvm_get_wall_clock_epoch(kvm)` (`ktime_get_real_ns() - get_kvmclock_ns(kvm)`), 并当场把算出的启动纪元 `pvclock_wall_clock` 写进客户机物理内存**! 而随后的 `KVM_SET_CLOCK` (`x86.c:4357-4401`) **只更新 `ka->kvmclock_offset`, 不会重写客户机内存里的 `pvclock_wall_clock`**!
     对比 `/code/dragonball-evolved/docs/kvm-boot-ordering.md:164-169` 与 `/code/dragonball-evolved/docs/drafts/snapshot.md:45` 当前草拟的顺序 (`先 KVM_SET_MSRS -> 后对齐 TSC -> 最后 KVM_SET_CLOCK`): 如果在新创建的 `VmFd` 上先跑了包含 `MSR_KVM_WALL_CLOCK_NEW` 的 `KVM_SET_MSRS` (此时 `get_kvmclock_ns` 接近 `0` 而非快照保存的运行时间 `T_uptime`), 客户机内存中的 `pvclock_wall_clock` 会被错写成 `host_realtime - 0`; 等后面 `KVM_SET_CLOCK` 把 `system_time` 恢复成 `T_uptime` 后, 客户机计算墙钟 (`wall_clock + system_time`) 会比真实时间**凭空快出整个快照前运行时长 `T_uptime`**!
     **正确顺序**: 先恢复各核除 `MSR_IA32_TSC_DEADLINE` 与 `MSR_KVM_WALL_CLOCK*` 外的 MSR (含 `MSR_IA32_TSC`) -> 完成多核 `KVM_VCPU_TSC_OFFSET` 对齐 (使 `nr_vcpus_matched_tsc + 1 == online_vcpus`, 从而激活 `use_master_clock`) -> **调用 `KVM_SET_CLOCK` 恢复 `kvmclock_offset`** -> **最后再写入各核的 `MSR_KVM_WALL_CLOCK_NEW` (若非零) 与 `MSR_IA32_TSC_DEADLINE`**!
   - **附: `KVM_SET_MSRS` 内部的另一对顺序**: `MSR_PLATFORM_INFO` 必须早于 `MSR_MISC_FEATURES_ENABLES` (`msrs.c:291-292, 1817-1823`), 且切勿将 `0x800..0x8ff` x2APIC 寄存器放进 `KVM_SET_MSRS` (否则写 `0x830` `APIC_ICR` 会真发 IPI, 写 `0x838` `APIC_TMICT` 会重置定时器覆盖 `KVM_SET_LAPIC`, 见 `lapic.c:2538-2540, 3514`).

7. **`KVM_SET_VCPU_EVENTS` 必须在所有其他 vCPU 静止的前提下, 放在 `SET_REGS`、`SET_SREGS`、`SET_MP_STATE`、`SET_LAPIC` 全部完成之后执行**:
   - 确保 `exception.pending`、`interrupt.injected`、`sipi_vector`、`KVM_APIC_INIT` 及 `KVM_REQ_TRIPLE_FAULT` 不被前面的寄存器/段/LAPIC 恢复动作覆盖 (`x86.c:3042-3153`, `linux/Documentation/virt/kvm/api.rst:1279-1304`).

---

### 3.4 汇总: 经内核源码核验后的冷恢复推荐严格序列 (修正版 Phase 6)

综合以上全部内核约束, 冷恢复 Phase 6 (紧接全部 `KVM_CREATE_VCPU` 之后, 若 Phase 1 已对 `VmFd` 调过 `KVM_SET_TSC_KHZ` 则可省去单核第 2 步) 的无瑕疵序列为:

1. **每核第一轮恢复**:
   `KVM_SET_CPUID2` -> (若未在 VM 级设置则 `KVM_SET_TSC_KHZ`) -> `KVM_SET_REGS` -> `KVM_SET_SREGS` (或 `KVM_SET_SREGS2`) -> `KVM_SET_MP_STATE` -> `KVM_SET_XSAVE` -> `KVM_SET_XCRS` -> `KVM_SET_DEBUGREGS` -> `KVM_SET_LAPIC` -> `KVM_SET_MSRS` (第一批: 含 `MSR_IA32_TSC` 与 `MSR_KVM_SYSTEM_TIME_NEW`, **暂扣下 `MSR_IA32_TSC_DEADLINE` 与 `MSR_KVM_WALL_CLOCK*`**).
2. **跨核 TSC 对齐与 VM 级时钟恢复**:
   多核 `KVM_SET_DEVICE_ATTR(KVM_VCPU_TSC_CTRL, KVM_VCPU_TSC_OFFSET)` 对齐 `l1_tsc_offset` -> **`KVM_SET_CLOCK`** (按策略清除或保留 `KVM_CLOCK_REALTIME`).
3. **每核第二轮收尾 (依赖对齐后的 `l1_tsc_offset` 与 `kvmclock_offset`)**:
   `KVM_SET_MSRS` (第二批: 写入非零 `MSR_KVM_WALL_CLOCK_NEW` / `MSR_KVM_WALL_CLOCK` 与 `MSR_IA32_TSC_DEADLINE`) -> `KVM_SET_VCPU_EVENTS` -> (可选, 若 `pv_time.active` 则调 `KVM_KVMCLOCK_CTRL` 并忽略 `-EINVAL`).
4. **VM 级中断芯片与定时器恢复**:
   `KVM_SET_PIT2` (注意无 HPET 下 `mode == 0` 的虚假 one-shot 边界) -> `KVM_SET_IRQCHIP` (PIC master / PIC slave / IOAPIC) -> 单次 `KVM_SET_GSI_ROUTING` -> 绑定 `KVM_IRQFD` / `KVM_IOEVENTFD` -> 注入恢复期设备通知中断 (若有).

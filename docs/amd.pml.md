# AMD SVM Page Modification Logging (PML) 与 Zen 6

调研基线: Linux v7.4-rc3 (aebb72744) 与 kvm-x86/next (cbe54fc3462, 2026-11-11), QEMU master (e9fa1f66f, 2026-11-13), AMD APM Vol.2 (24593) Rev 3.46 (2026-10).

## 结论

- AMD 在 APM Rev 3.45 (2026-07) 中首次公开 SVM PML, 由 CPUID `Fn8000_000A_ECX[4]` 报告.
- Linux 在 v7.4-rc1 合入 SVM PML, 默认开启 (`kvm_amd.pml=1`), 用于 KVM 脏页记录; kvm-x86/next 中只有一个相关后续修复.
- QEMU 没有任何 SVM PML 相关代码, 也不需要: PML 是 KVM 内部的脏页记录实现, 对 QEMU 透明.
- 关于 "Zen 6": APM, Linux, QEMU 均没有把 PML 与 Zen 6 (或任何具体型号) 关联. Linux 只检查 CPUID 位, 不检查 Zen 代数. 因此 Zen 6 是否支持 PML 以实际 CPUID 为准; 本文所有内容对任何报告该位的 AMD CPU 成立.

## 硬件接口 (APM Vol.2 §15.25.16, p645)

| 项 | 位置 | 含义 |
|---|---|---|
| CPUID | `Fn8000_000A_ECX[PML]` (bit 4) | 支持 PML. (APM 原文写成 `Fn8000_0000A`, 是笔误.) |
| PmlEn | VMCB 控制区 offset 90h bit 11 | VMRUN 时若置位且开启 nested paging, 则启用 PML |
| PML_BASE | VMCB 控制区 offset 1C8h | 4KB 对齐的 PML buffer 物理地址 |
| PML_INDEX | VMCB 控制区 offset 1D0h, bits 15:0 | 下一个要写入的 buffer 项索引 |
| VMEXIT_PML_FULL | exit code 407h | buffer 满 |

语义:

- guest 写访问导致 nested page table 项的 Dirty 位被置位时, 处理器把 4KB 对齐的 GPA 写到 `PML_BASE + PML_INDEX * 8`, 然后 `PML_INDEX` 减一. 记录的是 NPT D 位的 0→1 变化, 不是每次写.
- 写入前处理器检查索引是否在 0..1FFh 内. 不在范围内时, 写访问不执行, D 位不置位, 产生 `VMEXIT_PML_FULL`; 该 exit 不推进 guest rIP, 且对 SEV-ES/SEV-SNP guest 是 AE (Automatic Exit).
- #VMEXIT 时处理器把当前索引写回 VMCB 的 `PML_INDEX`.
- 处理完 `VMEXIT_PML_FULL` 或配置 PML 时, hypervisor 应把 `PML_INDEX` 写为 1FFh 以清空 buffer.
- 由于 PML 也记录 guest 页表项的写入, 一次 guest 写可能产生多条 GPA 记录.
- Rev 3.45 同时澄清了 Shutdown 拦截 (§15.14.3): 拦截 shutdown 后 VMCB 控制区仍有效 (offset 60h, 61h, 68h 除外), 只有 state save area 未定义. 这意味着 `PML_INDEX` 在 shutdown 后仍有效.

与 Intel VMX PML 的语义基本一致: 512 项, 每项 8 字节, 从 511 倒序写入, 满时 VM exit.

## Linux

### 主线: v7.4-rc1

补丁系列作者 Nikunj A Dadhania (AMD), 由 Sean Christopherson 合入, message-id `20260907063906.1964557-*-nikunj@amd.com`, 共 8 个提交:

| # | commit | 内容 |
|---|---|---|
| 1 | 1065274e5cb | KVM: VMX: Pass @vcpu, not @vmx to init_vmcs() |
| 2 | d75bb23606f | KVM: x86: Move PML page to common vcpu arch structure |
| 3 | e1e1934fea4 | KVM: x86: Carve out PML flush routine |
| 4 | 8ac111b6dc4 | KVM: VMX: Use cpu_dirty_log_size instead of enable_pml for PML checks |
| 5 | 8301c447b24 | KVM: x86: Carve out common dirty logging update |
| 6 | 732cf7ec322 | x86/cpufeatures: Add Page modification logging |
| 7 | 5ebaa85a746 | KVM: SVM: Use BIT_ULL for 64-bit misc_ctl bit definitions |
| 8 | 0d7fbc059f3 | KVM: SVM: Add Page modification logging support |

1-5 把 VMX 的 PML 基础设施提升为 x86 公共代码, 6 新增 `X86_FEATURE_PML`, 8 是 SVM 的实际实现.

### 实现要点

- **特性检测** (`arch/x86/kernel/cpu/scattered.c:58`, `arch/x86/kvm/svm/svm.c:5848`): `X86_FEATURE_PML` 是 scattered 位 `CPUID 0x8000000A ECX[4]`. 实际启用条件为 `pml && npt_enabled && cpu_feature_enabled(X86_FEATURE_PML)`, 即需要模块参数开启 (默认开启, `svm.c:182`, 只读 `0444`) 且启用 NPT.
- **公共 buffer 处理** (`arch/x86/kvm/x86.c:3955`, `kvm_flush_pml_buffer()`): PML 页放在 `vcpu->arch.pml_page`. 刷新时从 511 往下读到当前索引, 对每个 GPA 调用 `kvm_vcpu_mark_page_dirty()`. 按 CPU 写入顺序读取, 以保证 dirty ring 中的顺序与硬件一致. 因此 PML 同时服务于 dirty bitmap 和 dirty ring 两种用户态接口.
- **per-VM 开关** (`svm.c:5446`): 启用 PML 时 `kvm->arch.cpu_dirty_log_size = PML_LOG_NR_ENTRIES` (512). 公共 MMU 据此决定开启脏页记录时清 D 位 (由硬件记录) 而不是写保护. 由于 PML 工作在 NPT D 位层面, 对 SEV/SEV-ES/SEV-SNP guest 同样有效, 所有 AMD VM 统一设置, 不需要特殊处理加密 guest.
- **启用/关闭** (`svm.c:3400`, `svm_update_cpu_dirty_logging()`): 仅修改 vmcb01 的 `misc_ctl` bit 11 (`SVM_MISC_ENABLE_PML`), 并把 `VMCB_NPT` clean 位标脏. L2 运行时 `svm->vmcb` 指向 vmcb02, 所以要直接操作 vmcb01.
- **初始化** (`svm.c:1282`): `pml_addr` 在 VMCB 初始化时填写; `pml_index` 只在 reset 时初始化为 511, INIT 时保持不变, 以免丢掉尚未刷新的记录 (依据 APM 3.45 对 shutdown 后控制区有效性的澄清). PML 页通过 `snp_safe_alloc_page()` 分配 (`svm.c:1359`).
- **刷新时机** (`svm.c:3827`, `svm.c:3413`): 每次 VM exit 时, 若 VM 开启了脏页记录且不在 guest mode, 就顺带刷新 buffer 并把索引复位到 511. 因此 `VMEXIT_PML_FULL` 的处理函数 (`pml_full_interception()`, `svm.c:3428`) 只记录 tracepoint `kvm_pml_full`.
- **嵌套** (`arch/x86/kvm/svm/nested.c:906`, `nested.c:1832`, `svm.c:3752`): 硬件 PML 从不为 L2 开启. vmcb02 的 `pml_index` 设为 -1 (超出范围), 这样任何意外的 PML 写都会触发 `PML_FULL`. 所有 `SVM_EXIT_PML_FULL` 都由 L0 处理, 不反射给 L1. L2 运行期间 L1 内存的脏页记录走软件路径.
- **不暴露给 guest**: KVM 构造 `CPUID 0x8000000A` 时 ECX 固定为 0 (`arch/x86/kvm/cpuid.c:1852`), L1 hypervisor 看不到 PML.

### kvm-x86/next

- bdd05706f14 (Shivansh Dhiman, AMD) "KVM: SVM: Clear VMCB save area instead of entire VMCB on shutdown intercept": 依据 APM 3.45, shutdown 拦截后只清 save area 和三个未定义的控制区字段 (int_ctl[15:0], int_state), 不再清零整个 VMCB. 这让 PML 地址和索引等控制区状态在 shutdown→INIT 后得以保留, 与上面 "INIT 时不重置 `pml_index`" 相互配合.

### 与 Zen 6 的关系

Linux 定义了合成特性 `X86_FEATURE_ZEN6` (v6.15 引入, 24ee8d9432b; 型号范围在 v6.18 847ebc44767, v7.1 b5f53e6d3d3 扩展), 由 `arch/x86/kernel/cpu/amd.c:519` 对 family 0x1A 的特定型号设置. PML 代码不引用它. 只要 CPUID 报告 PML 位, 任何 AMD CPU 都会启用.

## QEMU

- QEMU 没有 SVM PML 相关代码. `target/i386/cpu.c` 中只有 VMX 的 `vmx-pml` (嵌套 VMX 特性位), 与 SVM 无关.
- `FEAT_SVM` 只对应 `CPUID 0x8000000A EDX` (`target/i386/cpu.c:1173`), 构造 guest CPUID 时 ECX 固定为 0 (`cpu.c:9239`). 即使 KVM 将来向 L1 暴露 PML, QEMU 当前也不会传递该位.
- QEMU 的脏页跟踪通过 KVM 的 dirty bitmap (`KVM_GET_DIRTY_LOG` / `KVM_CLEAR_DIRTY_LOG`) 或 dirty ring (`KVM_CAP_DIRTY_LOG_RING*`, `accel/kvm/kvm-all.c:1821`). KVM 在内部用 PML 产生这些数据, QEMU 无需改动即可受益, 主要效果是热迁移和脏页速率统计期间写保护缺页减少.
- QEMU master 中没有 Zen 6 CPU model, 最新的 AMD EPYC model 是 `EPYC-Turin` (`cpu.c:7220`).

## 未覆盖

- 尚未检索 lore 上未合入的相关系列 (例如向 L1 暴露 PML).
- 无硬件实测数据; 哪些 Zen 6 型号报告 PML 位, 需在实机上读 CPUID `0x8000000A` ECX 确认.

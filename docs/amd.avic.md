# AMD AVIC 与 Zen 6

调研基线: Linux v7.4-rc3 (aebb72744) 与 kvm-x86/next (cbe54fc3462, 2026-11-11), QEMU master (e9fa1f66f, 2026-11-13), AMD APM Vol.2 (24593) Rev 3.46 (2026-10).

## 结论

- 与 Zen 6 一代相关的 AVIC 变化有两项:
  1. **x2AVIC 支持 4096 个 vCPU** (APM Rev 3.43, 2025-06; CPUID `Fn8000_000A_ECX[x2AVIC_EXT]` bit 6). Linux v6.19 支持.
  2. **Linux 默认开启 AVIC 的范围包含 Zen 6** (v6.18): auto 模式下对 Zen 4 以及 family 0x1A 及以后的 CPU, 只要支持 x2AVIC 就默认开启.
- APM, Linux, QEMU 都没有说 x2AVIC_EXT 是 Zen 6 独有或 Zen 6 必有. Linux 只按 CPUID 位启用; 某个 Zen 6 型号是否支持, 以实机 CPUID 为准.
- kvm-x86/next 中没有新的 AVIC 特性.
- QEMU 没有 AVIC 专门代码 (AVIC 完全在 KVM 内部), 也没有 Zen 6 CPU model. 与之相关的是 QEMU 的 vCPU/APIC ID 上限, 以及它如何设置 `KVM_CAP_MAX_VCPU_ID`.

## 硬件接口 (APM Vol.2 §15.29)

### CPUID

| 位 | 含义 | APM 位置 |
|---|---|---|
| `Fn8000_000A_EDX[AVIC]` (bit 13) | 支持 AVIC (xAPIC MMIO 接口) | §15.29.7, p667 |
| `Fn8000_000A_EDX[x2AVIC]` (bit 18) | 支持 x2AVIC (x2APIC MSR 接口) | §15.29.7, §15.29.10 |
| `Fn8000_000A_ECX[x2AVIC_EXT]` (bit 6) | x2AVIC 下最多 4096 个 vCPU | §15.29.4.3, §15.29.5.2, p660 |

### x2AVIC_EXT 带来的变化

- **`AVIC_PHYSICAL_MAX_INDEX`** 占 VMCB offset 0F8h 的低 12 位 (该字段同时存放 Physical APIC ID Table 指针). VMRUN 在以下情况失败并产生 `VMEXIT_INVALID`:
  - xAVIC 模式下该值大于 255;
  - x2AVIC 模式下, 且 `x2AVIC_EXT = 0` 时, 该值大于 511.

  `x2AVIC_EXT = 1` 时, x2AVIC 模式的上限扩展到 4095 (12 位全用).
- **Physical APIC ID Table**: `x2AVIC_EXT = 0` 时固定为一个 4KB 页, 最多 512 个 vCPU. `x2AVIC_EXT = 1` 时最多为 8 个物理连续的 4KB 页, 页数等于 `AVIC_PHYSICAL_MAX_INDEX[11:9] + 1`. 表可以稀疏填充, 以 valid 位标记已分配的 ID; 最后一个有效项的索引写在 `AVIC_PHYSICAL_MAX_INDEX`.
- 其余结构 (vAPIC backing page, Logical APIC ID Table) 仍各为一个 4KB 页. APM 在 §15.29.5 写明 "Future implementations may expand the size".
- x2AVIC 的启用方式不变: VMCB offset 60h 的 AVIC Enable (bit 31) 和 x2AVIC Mode Enable (bit 30) 同时置 1 (§15.29.10, p671).

## Linux

### 1. x2AVIC 4K vCPU: v6.19

作者 Naveen N Rao (AMD), 与 Suravee Suthikulpanit 共同开发, lore id `*.1757009416.git.naveen@kernel.org`:

| commit | 内容 |
|---|---|
| 574ef752d4a | KVM: SVM: Limit AVIC physical max index based on configured max_vcpu_ids |
| f2f6e67a56d | KVM: SVM: Add a helper to look up the max physical ID for AVIC |
| 83f3cbcd3a9 | KVM: SVM: Replace hard-coded value 0x1FF with the corresponding macro |
| ca11d9d35e9 | KVM: SVM: Expand AVIC_PHYSICAL_MAX_INDEX_MASK to be a 12-bit field |
| 54ffe74cc4a | KVM: SVM: Move AVIC Physical ID table allocation to vcpu_precreate() |
| 5d0316e25de | x86/cpufeatures: Add X86_FEATURE_X2AVIC_EXT |
| 940fc47cfb0 | KVM: SVM: Add AVIC support for 4k vCPUs in x2AVIC mode |

实现要点:

- **特性位** (`arch/x86/include/asm/cpufeatures.h:538`, `arch/x86/kernel/cpu/scattered.c:59`): `X86_FEATURE_X2AVIC_EXT` 是 scattered 位 `CPUID 0x8000000A ECX[6]`.
- **上限常量** (`arch/x86/include/asm/svm.h:293-310`): `AVIC_PHYSICAL_MAX_INDEX_MASK` 扩为 `GENMASK_ULL(11, 0)`; `AVIC_MAX_PHYSICAL_ID = 0xFE` (xAVIC), `X2AVIC_MAX_PHYSICAL_ID = 0x1FF`, `X2AVIC_4K_MAX_PHYSICAL_ID = 0xFFF`.
- **启动时选择上限** (`arch/x86/kvm/svm/avic.c:1323`): 根据 `X86_FEATURE_X2AVIC_EXT` 设置全局 `x2avic_max_physical_id`, 并打印 `x2AVIC enabled (max N vCPUs)`. 所有支持 x2AVIC 的平台都会打印, 方便确认 4K 是否生效.
- **最大 physical ID** (`avic.c:149`, `__avic_get_max_physical_id()`): 取 `min(kvm->arch.max_vcpu_ids - 1, 架构上限)`. 架构上限在 vCPU 处于 x2APIC 模式时是 `x2avic_max_physical_id`, 否则是 `AVIC_MAX_PHYSICAL_ID`. 注意 `KVM_CAP_MAX_VCPU_ID` 实际表示 "最大 APIC ID + 1".
- **写入 VMCB** (`avic.c:174`, `avic_activate_vmcb()`): 每次激活 AVIC 时按 vCPU 当前 APIC 模式重写 `AVIC_PHYSICAL_MAX_INDEX`, 所以 xAVIC 与 x2AVIC 之间的运行时切换会同步更新上限.
- **表的分配** (`avic.c:282`, `avic.c:288`): Physical ID Table 在 `vcpu_precreate()` 阶段按 x2AVIC 最大可能 ID 分配, 因为此时还不知道 guest 的 APIC 模式. 大小为 `get_order((max_id + 1) * 8)`, 即最多 order 3 (8 页). 由于受 `max_vcpu_ids` 限制, 用户态把 `KVM_CAP_MAX_VCPU_ID` 设小时表也随之变小.
- **ID 超限** (`avic.c:433`): vCPU ID 超出 AVIC 可寻址范围时不拒绝创建 vCPU, 而是设置 `APICV_INHIBIT_REASON_PHYSICAL_ID_TOO_BIG`, 整个 VM 退回软件 APIC. 这一行为来自 v6.17 的 1aa6e256e46.
- **GA tag 布局**: `AVIC_VCPU_IDX_MASK` 与 `AVIC_VM_ID_SHIFT` 由 `AVIC_PHYSICAL_MAX_INDEX_MASK` 推导 (`avic.c:47-49`). 扩为 12 位后, IOMMU GA log tag 中 vCPU 索引占 12 位, VM ID 的位数相应减少.

### 2. 默认开启 AVIC: v6.18

作者 Naveen N Rao 与 Sean Christopherson, lore id `20250919215934.1590410-*-seanjc@google.com`. 关键提交是 ca2967de5a5 "KVM: SVM: Enable AVIC by default for Zen4+ if x2AVIC is support"; 同系列还有 b1466535316, ad65dca2ca4, ce4253e21fa, a9095e4fc43, eb44ea6a7aa, 44bfe1f0490 等重构.

- `kvm_amd.avic` 改为三态: `y`, `n`, `auto` (默认 auto, 内部用 -1 表示); sysfs 中始终显示为布尔值.
- **auto 的判定** (`avic.c:1267`, `avic_want_avic_enabled()`): `X86_FEATURE_X2AVIC && (X86_FEATURE_ZEN4 || family >= 0x1A)`. 内核的合成 ZenX 位互斥, 一个 CPU 最多设一个, 所以 Zen 5 及以后要用 family 判断. 因此 **Zen 6 (family 0x1A) 在支持 x2AVIC 时默认开启 AVIC**.
- 提交说明的理由: 从 Zen 4 起 AVIC 与 x2AVIC 功能完整, 没有已知 errata. 只在也支持 x2AVIC 时才默认开启, 以免默认启用不完整的 APIC 虚拟化.
- **其他前置条件** (`avic.c:1281-1305`):
  - 需要 NPT;
  - 需要 `X86_FEATURE_AVIC` (x2AVIC 以 AVIC 为前提, 否则报 FW_BUG);
  - 在启用 SEV-SNP 的主机上需要 `HvInUseWrAllowed`, 否则禁用 AVIC (v6.13 d81cadbe164, Suravee Suthikulpanit).
- **IPI 虚拟化** (`avic.c:1341`): 只在 family 0x17 (Zen 1/2) 和 Hygon 0x18 上因 erratum 1235 关闭, 与 Zen 6 无关.

### 3. v7.0 至 v7.4 的后续修复 (对所有代数生效)

- 8b47740b3ae, 4fa9a3767d1 (v7.3): 把 per-VM AVIC 初始化全部移到 vCPU precreate 阶段.
- 86a24feec19, 12e0d427c33, 88c15bbd43a (v7.3): 增加 "vCPU 是否可被 AVIC 寻址" 的检查; vCPU 创建失败时清除 Physical ID Table 项.
- 7f4b7092d9a, 8c63179d975 (v7.2): x2AVIC 只对 KVM 实际支持或硬件实际加速的 MSR 关闭拦截.
- a9e18aa3263 (v7.1): xAVIC→x2AVIC 切换时刷新当前 TLB.
- cfbe371194d (v6.19): 仅在启用 x2AVIC 时才按 x2AVIC 上限检查 vCPU ID.
- 3989a6d036c, 87d0f901a9b (v7.0): 有 in-kernel APIC 时总是初始化 AVIC VMCB 字段; AVIC 激活/关闭时同步 CR8 写拦截.

### 4. kvm-x86/next

没有 AVIC 新特性. 唯一与 AVIC 路径邻近的是 d41766c4506 (Yosry Ahmed) "KVM: SVM: Update tracked pCPU on pCPU switch", 它修复 vmcb01/vmcb02 在 pCPU 切换时的跟踪与 ASID 复用问题.

### 5. 其他约束

- **guest 可见性**: KVM 的 `CPUID 0x8000000A` ECX 固定为 0 (`arch/x86/kvm/cpuid.c:1852`), 所以 L1 看不到 x2AVIC_EXT. 嵌套运行时 AVIC 被 `APICV_INHIBIT_REASON_NESTED` 抑制 (`arch/x86/kvm/svm/svm.h:943`).
- **单 VM vCPU 上限**: 由 `CONFIG_KVM_MAX_NR_VCPUS` 决定, 范围 1024-4096, 默认 1024, 开启 MAXSMP 时为 4096 (`arch/x86/kvm/Kconfig:240`). `KVM_MAX_VCPU_IDS = KVM_MAX_VCPUS * KVM_VCPU_ID_RATIO`. 想用满 x2AVIC 的 4096 个 vCPU, 宿主内核需要相应配置.
- **Zen 6 识别**: `X86_FEATURE_ZEN6` 由 `arch/x86/kernel/cpu/amd.c:519` 对 family 0x1A 的型号 0x50-0x5f, 0x80-0xaf, 0xc0-0xcf, 0xd8-0xef 设置 (v6.15 24ee8d9432b 引入, 之后在 v6.18 847ebc44767, v7.1 b5f53e6d3d3 扩展). AVIC 代码不引用此位, 只用 family 判断.

## QEMU

- **CPUID**: `FEAT_SVM` 只覆盖 `CPUID 0x8000000A EDX`; 其中有 `avic` (bit 13), 没有 `x2avic` (bit 18) (`target/i386/cpu.c:1173`). 构造 guest CPUID 时 ECX 固定为 0 (`cpu.c:9239`). 这些位只影响嵌套 SVM 下 L1 看到的 CPUID, 与宿主上 KVM 是否为 guest 使用 AVIC 无关.
- **CPU model**: master 中最新的 AMD model 是 `EPYC-Turin` (`cpu.c:7220`), 没有 Zen 6 model; git 历史中也没有 x2AVIC 或 Zen 6 相关提交.
- **vCPU 与 APIC ID 上限**:
  - q35 最新机器类型 `max_cpus = 4096` (`hw/i386/pc_q35.c:365`).
  - APIC ID 超过 255 时, 必须使用 in-kernel irqchip 并启用 `KVM_CAP_X2APIC_API`, 否则 QEMU 启动失败 (`hw/i386/x86-common.c:99`).
  - QEMU 用 `KVM_CAP_MAX_VCPU_ID` 把 `apic_id_limit` (最大 APIC ID + 1, 由 `-smp maxcpus` 和拓扑推导) 告诉 KVM (`hw/i386/x86-common.c:107`, `target/i386/kvm/kvm.c:7154`). 这决定了 KVM 分配的 Physical ID Table 页数和 `AVIC_PHYSICAL_MAX_INDEX`.
  - 拓扑中如果有空洞 (非 2 的幂的 die/core/thread 数), APIC ID 会比 vCPU 数大. 这可能让 APIC ID 超过 4095, 从而触发 `PHYSICAL_ID_TOO_BIG` 抑制.
- **其他**: QEMU 中的 `hv-avic` (`hv-apicv`) 只是 Hyper-V enlightenment, 告诉 Windows guest 宿主有 APICv/AVIC, 不控制 AVIC 本身 (`target/i386/kvm/kvm.c:1096`).

## 未覆盖

- 尚未检索 lore 上未合入的相关系列 (例如 Secure AVIC 的后续工作, QEMU 的 Zen 6 CPU model).
- 无硬件实测数据; 哪些 Zen 6 型号报告 x2AVIC_EXT, 需在实机上读 CPUID `0x8000000A` ECX 确认.

# 内存试验台观测记录

> 本文件记录 `crates/vmm/src/memlab/` 试验台产出的内核与运行时实测事实, 与 `docs/drafts/memory-research.md` 和 `docs/drafts/memory-survey.md` 配套. 每条记录包含: 场景、环境、观测、结论、影响的问题. 只陈述实测结果, 不做超出数据的推断.

## 公共环境

- 宿主内核: Linux `7.0.0-44-generic` (`CONFIG_HZ=1000`)
- 宿主 CPU: `Intel(R) Xeon(R) 6982P-C` (`nproc = 192` 逻辑核)
- shmem 透明大页: `/sys/kernel/mm/transparent_hugepage/shmem_enabled = never` (shmem 按 4 KiB 页分配, 影响 SPTE 数量)
- 命令: F1-F8 为 debug 模式 `cargo test -p vmm memlab -- --nocapture --test-threads=1`; F9-F12 (S3) 为 release 构建 (`lto = "fat"`, `codegen-units = 1`) 下 `cargo test -p vmm --release memlab::s3 -- --nocapture --test-threads=1`
- 试验台 VM 使用内核 irqchip, guest `hlt` 不会产生 `KVM_EXIT_HLT`, 场景以 `PORT_DONE` 结束.

## F1: 跨 memslot 访问、倒序文件偏移与未映射空洞 MMIO

- **场景**: S1 精简版 (`crates/vmm/src/memlab/s1_static_layout.rs`, `s1_straddling_slot_load_and_hole_mmio`)
- **环境**: 见公共环境; 8 MiB sealed `memfd` (`F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_SEAL`) 与 8 MiB `PROT_NONE` 预留虚拟地址空间 (`VA = base + GPA`); slot 1 (`0x20_0000..0x30_0000` -> file `0x50_0000`) 与 slot 2 (`0x30_0000..0x40_0000` -> file `0x20_0000`) 在 GPA 相邻而文件偏移不相邻且倒序; `0x10_0000..0x20_0000` 为无 memslot 空洞.
- **观测**:
  - guest 从 GPA `0x2f_fffe` 执行 32 位跨槽加载, 读到预期拼接值 `0x6655_4433` (低 2 字节来自 slot 1 末尾, 高 2 字节来自 slot 2 开头).
  - guest 向 GPA `0x30_0004` 写入 `0xcafe_f00d`, 宿主绕过映射调用 `pread(memfd, 0x20_0004)` 读回 `0xcafe_f00d`.
  - guest 读空洞 `0x18_0000` 触发 4 字节 `MmioRead` 并收到宿主填入的 `0x5a5a_5a5a`; 写空洞 `0x18_0010` 触发 4 字节 `MmioWrite` (`0x1234_5678`).
- **结论**: 在单 sealed `memfd` + `MAP_SHARED | MAP_FIXED` 预留虚拟地址模型下, KVM 正确处理跨相邻 memslot 的非对齐加载、独立文件偏移映射与未映射空洞的 MMIO 陷入; 静态路径语义符合预期.
- **影响的问题**: Q2, Q3, I1, H1.

## F2: KVM 不支持带不同后备的 memslot 原地替换

- **场景**: S4 前置检查 (`crates/vmm/src/memlab/s4_replace_slot.rs`, `kvm_rejects_in_place_backing_change`)
- **环境**: 见公共环境; slot 1 (`0x20_0000..0x40_0000`) 已指向后备 A, 后备 B 同大小且已映射在预留空间的另一偏移.
- **观测**:
  - 对已存在的 slot 1 调用 `KVM_SET_USER_MEMORY_REGION`, 保持 GPA 与长度不变而更换 `userspace_addr` 为后备 B, 返回 `EINVAL`.
  - 以另一 slot ID (slot 2) 在同一 GPA 区间注册后备 B, 返回 `EEXIST`.
- **结论**: 实测与 `linux/virt/kvm/kvm_main.c:2115-2129` 一致. KVM 不提供替换 memslot 宿主后备的原子 ioctl, 也不允许在旧 slot 存活时建立重叠的新 slot; 更换同一 GPA 区间的后备只能通过 "先 delete 后 create" 两步完成.
- **影响的问题**: Q6.

## F3: `delete_memslot` + `set_memslot` 过渡期对运行中 guest 可见

- **场景**: S4 主探针 (`crates/vmm/src/memlab/s4_replace_slot.rs`, `replace_slot_while_guest_reads`)
- **环境**: 见公共环境; 32 位平坦保护模式 guest 在紧循环中持续读取 GPA `0x20_0000`, 每次读值变化时通过 PIO 汇报; 控制线程连续执行 200 次 `delete_memslot(1)` + `set_memslot(1)` 在后备 A (`0xaaaa_aaaa`) 与后备 B (`0xbbbb_bbbb`) 间交替切换, 宿主对 `0x20_0000` 的 `MmioRead` 返回哨兵值 `0x5e5e_5e5e`.
- **观测** (连续 3 次独立运行):

| 运行 | 观测到空洞 (次 / 200) | MMIO 总次数 | 单轮最大 MMIO 次数 | `delete_memslot` 中位数 / 最大值 (us) | `set_memslot` 中位数 / 最大值 (us) |
| :--- | :--- | :--- | :--- | :--- | :--- |
| Run 1 | 200 / 200 | 386 | 4 | 65.7 / 81.0 | 11.7 / 81.5 |
| Run 2 | 200 / 200 | 388 | 4 | 65.7 / 103.2 | 9.9 / 49.8 |
| Run 3 | 200 / 200 | 377 | 3 | 65.7 / 135.5 | 9.9 / 33.2 |

  全部 600 轮替换均满足安全性断言: 每轮汇报序列均为 `[SENTINEL, new]`, 未出现第三种值, 未出现旧值回流, 也未发生卡死.
- **结论**:
  - 在无 vCPU 抑制的情况下, 活跃读循环中的 guest 几乎必然 (本实验 600/600 轮) 落入 `delete_memslot` 与 `set_memslot` 之间的空洞, 并以 `MmioRead` 陷入用户态 (每轮 1~4 次).
  - 因此, 凡需要以不同后备替换运行中 guest 可访问 GPA 区间的操作 (如 BAR 重映射、区域拆分/合并), 不可指望两步 ioctl "快到 guest 看不见"; 要么在变更窗口内抑制/暂停 vCPU, 要么保证协议上 guest 此时不得访问该区间, 或由 MMIO 路径明确兜底.
  - 本机默认 quirk (`KVM_X86_QUIRK_SLOT_ZAP_ALL` 未关闭) 下, `delete_memslot` 中位数约 65.7 us, 显著高于 `set_memslot` (约 9.9~11.7 us); S8 将进一步测量关闭 `SLOT_ZAP_ALL` 与多 slot 数量下的耗时差异.
- **影响的问题**: Q5, Q6.

## F4: `KVM_X86_QUIRK_SLOT_ZAP_ALL` 对无关 memslot 删除后的重新缺页代价

- **场景**: S8 部分探针 (`crates/vmm/src/memlab/s8_slots.rs`, `s8_slot_zap_all_refault_cost`)
- **环境**: 见公共环境 (`shmem_enabled = never`, 256 MiB 对应 65536 个 4 KiB 页); slot 1 为 256 MiB 扫描区 (`0x1000_0000..0x2000_0000`), slot 2 为无关的 2 MiB 探测区 (`0x3000_0000..0x3020_0000`); 使用单线程解释器 `Interp` 按 4 KiB 步长全量写扫 slot 1. 先测首次冷扫 (`t_cold`) 与 3 次热扫中位数 (`t_warm`), 再连续 5 轮测量 `delete_memslot(2)`、`delete` 后重扫、`set_memslot(2)`、`set` 后重扫的中位数.
- **观测** (3 次独立运行, `cargo test -p vmm memlab::s8 -- --nocapture --test-threads=1`):

| 运行 | 配置 | `t_cold` (ms) | `t_warm` (ms) | `t_del` (us) | `t_after_del` (ms) | `t_set` (us) | `t_after_set` (ms) |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| Run 1 | `default` | 213.17 | 1.00 | 1782.1 | 85.60 | 26.3 | 0.62 |
| Run 1 | `slot_zap_all_disabled` | 208.87 | 0.61 | 20.8 | 0.56 | 15.6 | 0.71 |
| Run 2 | `default` | 212.54 | 1.00 | 1794.2 | 93.46 | 30.0 | 0.71 |
| Run 2 | `slot_zap_all_disabled` | 210.76 | 0.65 | 20.4 | 0.59 | 13.1 | 0.97 |
| Run 3 | `default` | 210.76 | 0.79 | 1792.4 | 87.00 | 29.1 | 0.63 |
| Run 3 | `slot_zap_all_disabled` | 208.74 | 0.83 | 21.2 | 0.75 | 16.1 | 0.78 |

  全部运行的功能断言通过 (首尾页读回最后写入值, `mmio_exits == 0`).
- **结论**:
  - 默认开启 `KVM_X86_QUIRK_SLOT_ZAP_ALL` 时, 删除一个毫不相干的 2 MiB slot 本身耗时约 `1.78~1.79 ms`, 且迫使 256 MiB 扫描区全部 4 KiB SPTE 重新缺页, 紧随其后的扫描耗时从约 `0.8~1.0 ms` 暴涨至 `85.6~93.5 ms` (约 85~110 倍).
  - 通过 `KvmVm<NoIrqchip>::disable_slot_zap_all()` 关闭该 quirk 后, `delete_memslot(2)` 降至约 `20.4~21.2 us` (约 85 倍加速), 其后 256 MiB 扫描保持在 `0.56~0.75 ms`, 与热扫无异; `set_memslot` 在两种配置下均不触发无关 slot 失效.
  - 凡支持动态删/移 memslot (`virtio-mem`, 热拔, BAR 重映射) 的 VM 应在创建阶段默认关闭 `KVM_X86_QUIRK_SLOT_ZAP_ALL`.
- **影响的问题**: Q6, S8.

## F5: memslot 更新延迟与现有 slot 数量的关系

- **场景**: S8 部分探针 (`crates/vmm/src/memlab/s8_slots.rs`, `s8_memslot_update_latency_vs_slot_count`)
- **环境**: 见公共环境; 无 irqchip 与 vCPU 的裸 `KvmVm<NoIrqchip>`, 预置 `N in {1, 32, 128, 509}` 个 2 MiB memslot (别名同一已映射 HVA), 随后对第 `N` 号探测 slot 反复执行 50 次 `set_memslot` + `delete_memslot`.
- **观测**:
  - `KVM_CAP_NR_MEMSLOTS = 32764`.
  - 3 次独立运行中各组合的中位数与最大值 (us):

| 配置 | `N` | Run 1 `set` med / max | Run 1 `del` med / max | Run 2 `set` med / max | Run 2 `del` med / max | Run 3 `set` med / max | Run 3 `del` med / max |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| `default` | 1 | 9.4 / 14.3 | 13.7 / 17.6 | 8.2 / 11.3 | 13.6 / 18.6 | 8.2 / 12.3 | 13.6 / 18.6 |
| `default` | 32 | 8.5 / 9.9 | 13.7 / 17.8 | 8.1 / 11.1 | 13.6 / 18.7 | 7.8 / 15.6 | 13.6 / 16.9 |
| `default` | 128 | 8.1 / 12.9 | 13.6 / 17.2 | 8.3 / 3010.5 | 13.6 / 14.7 | 8.3 / 14.1 | 13.7 / 17.9 |
| `default` | 509 | 8.3 / 15.0 | 13.8 / 15.8 | 8.3 / 13.9 | 13.8 / 23.2 | 8.1 / 12.6 | 13.7 / 17.0 |
| `slot_zap_all_disabled` | 1 | 7.6 / 14.0 | 13.6 / 16.4 | 7.8 / 16.2 | 13.7 / 16.6 | 7.7 / 11.2 | 13.7 / 18.8 |
| `slot_zap_all_disabled` | 32 | 7.9 / 14.0 | 13.6 / 16.5 | 7.9 / 13.9 | 13.6 / 16.8 | 7.8 / 15.2 | 13.7 / 17.6 |
| `slot_zap_all_disabled` | 128 | 8.1 / 13.4 | 13.6 / 17.3 | 8.2 / 15.0 | 13.6 / 17.3 | 7.9 / 13.7 | 13.7 / 18.1 |
| `slot_zap_all_disabled` | 509 | 8.3 / 13.5 | 13.7 / 17.0 | 7.9 / 12.4 | 13.6 / 15.8 | 8.3 / 15.0 | 13.7 / 3015.4 |

- **结论**:
  - 在 Linux 7.0 上, `N` 从 1 增至 509 时, 无活跃 SPTE 场景下的 `set_memslot` (中位数 `7.6~9.4 us`) 与 `delete_memslot` (中位数 `13.6~13.8 us`) 基本呈常数耗时, 未见随 slot 数量线性增长 (偶发约 3 ms 尾延迟峰值).
  - 结合 F4 可见, 在新内核上 slot 数量本身 (数百量级) 不是 memslot 控制面瓶颈, 真正的延迟陷阱是未关闭 `SLOT_ZAP_ALL` 时的全量 SPTE 失效以及老内核 509 个 slot 上限.
- **影响的问题**: Q6.

## F6: 已映射 sealed `memfd` 上 `PUNCH_HOLE` 与 `MADV_REMOVE` 等价

- **场景**: S6 部分探针 (`crates/vmm/src/memlab/s6_discard.rs`, `s6_punch_hole_on_mapped_memfd_reads_zero` 与 `s6_madv_remove_matches_punch_hole`)
- **环境**: 见公共环境; 4 MiB sealed `memfd` (`F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_SEAL`) 以 `MAP_SHARED` 映射到预留 VA 并挂入 KVM memslot; guest 先向相邻页 `X` (`0x20_0000`) 写入 `0x1111_1111`、向 `Y` (`0x20_1000`) 写入 `0x2222_2222`, 丢页前 `allocated_bytes = 12288` (3 个 4 KiB 页: 代码页 + X + Y).
- **观测**:

| 操作 | `allocated_bytes` 前 / 后 | `pread(X)` | guest `read(X)` | guest `read(Y)` | 宿主映射 `read_u32(X)` | 后续重写 `X` 后 `pread(X)` |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| `fallocate(PUNCH_HOLE, KEEP_SIZE)` | 12288 / 8192 | `0` | `0` | `0x2222_2222` | `0` | `0x3333_3333` |
| `madvise(MADV_REMOVE)` | 12288 / 8192 | `0` | `0` | `0x2222_2222` | `0` | - |

  两项测试 `mmio_exits == 0`.
- **结论**: 在未施加 `F_SEAL_WRITE` 的 sealed `memfd` 上, 保持 `MAP_SHARED` 与 KVM memslot 不变时, `fallocate(PUNCH_HOLE | KEEP_SIZE)` 与 `madvise(MADV_REMOVE)` 均立即释放对应 4 KiB 后备页并使 guest EPT 与宿主映射同步看到零页, 不影响相邻页, 且重新写入可正常重新分配. 这验证了 H1 ("映射与 VM 同寿, 回收靠丢页") 在 memfd 后备上的内核基础.
- **影响的问题**: Q5, Q7, H1, S6.

## F7: `MADV_DONTNEED` 作用于 `MAP_SHARED` `memfd` 不丢弃内容

- **场景**: S6 部分探针 (`crates/vmm/src/memlab/s6_discard.rs`, `s6_madv_dontneed_on_shared_memfd_keeps_contents`)
- **环境**: 同 F6 (`allocated_bytes` 前值 `12288`).
- **观测**:

| 操作 | `allocated_bytes` 前 / 后 | guest `read(X)` | `pread(X)` | `mmio_exits` |
| :--- | :--- | :--- | :--- | :--- |
| `madvise(MADV_DONTNEED)` | 12288 / 12288 | `0x1111_1111` | `0x1111_1111` | 0 |

- **结论**: 对 `MAP_SHARED` 的 `memfd` 映射调用 `MADV_DONTNEED` 既不释放页缓存也不清零数据; `balloon` 与 `virtio-mem` 在 `memfd` 后备上必须使用 `fallocate(PUNCH_HOLE | KEEP_SIZE)` 或 `madvise(MADV_REMOVE)`, 不能沿用匿名私有映射的 `MADV_DONTNEED`.
- **影响的问题**: Q7.

## F8: 持有页引用者在打洞后仍看到旧页 (视图分裂)

- **场景**: S6 部分探针 (`crates/vmm/src/memlab/s6_discard.rs`, `s6_page_reference_survives_punch_hole`)
- **环境**: 同 F6; 在打洞前经 `vmsplice` 把页 `X` 放入管道 (内核以 `iov_iter_get_pages2` 持有该物理页引用, 近似 DMA 固定语义), 再对文件偏移 `0x20_0000` 执行 `fallocate(PUNCH_HOLE | KEEP_SIZE)`.
- **观测**:

| `allocated_bytes` 前 / 后 | `pread(X)` | guest `read(X)` | 从管道读回前 4 字节 | `mmio_exits` |
| :--- | :--- | :--- | :--- | :--- |
| 12288 / 8192 | `0` | `0` | `0x1111_1111` | 0 |

- **结论**: Linux 页缓存打洞不会因外部仍持有该物理页引用而报错或阻止; 打洞后 `memfd` 与 guest 看到全新的零页, 而页引用持有者仍指向脱离的旧物理页, 形成静默的 CPU / DMA 视图分裂. 不变量 I7 ("被 DMA 固定的页面不会被丢弃或回收") 无法依赖内核拦截, 必须由 VMM 协议层在丢页之前强制撤销 DMA 映射或拒绝丢页.
- **影响的问题**: Q8, I7.

## F9: 无屏障打洞下的旧视图写入重分配窗口 (S3a)

- **场景**: S3a (`crates/vmm/src/memlab/s3_reclaim.rs`, `s3_discard_window_short_readers`)
- **环境**: 见公共环境 (`--release` 构建); 64 KiB (16 页) sealed `memfd` 映射到与测试同寿的 `Reservation` (按 H1 构造消除 P2); 4 个短读者 Worker 线程循环读取 `View { plugged }` 并在 `plugged == true` 时自旋 `delay_ns` 纳秒后向块内轮换写页; 控制线程连续 500 轮交替 `plugged=true` (等 50 us) -> `plugged=false` -> (按变体决定是否等 QSBR 宽限期) -> `punch_hole(0, 64 KiB)` -> 排空在途写入后检查 `allocated_bytes() > 0`.
- **观测** (3 次独立 `--release` 运行, 每轮 500 次):

| 变体 | `delay_ns` | Run 1 重分配轮数 / 500 | Run 2 重分配轮数 / 500 | Run 3 重分配轮数 / 500 | 合计 / 1500 |
| :--- | :--- | :--- | :--- | :--- | :--- |
| `no_barrier` | 0 | 0 | 0 | 0 | 0 |
| `no_barrier` | 2000 | 3 | 2 | 1 | 6 |
| `qsbr` | 0 | 0 | 0 | 0 | 0 |
| `qsbr` | 2000 | 0 | 0 | 0 | 0 |

- **结论**:
  - `delay_ns = 0` 时, 单次 `write_volatile` 耗时极短 (纳秒级), 落入 `fallocate(PUNCH_HOLE)` 进入内核窗口的概率极低, 3 次共 1500 轮均测得 0.
  - 引入 2 us (`delay_ns = 2000`) 模拟真实设备在位图检查与写入之间的描述符处理耗时后, `no_barrier` 在全部 3 次运行中均复现了旧视图写入落入已打洞页导致宿主内存静默重分配的窗口 (合计 6/1500 轮), 实证了 `docs/drafts/memory-q5.md` §1 与 TLA+ `NoBarrier.cfg` 反例所指出的 P3 缺口.
  - 启用 `qsbr` 屏障后, 两种延迟下合计 3000 轮均为 0 重分配.
- **影响的问题**: Q5, R1, I4, S3.

## F10: 仅 QSBR 无法保护离线长寿命读者, 必须叠加租约 (S3b)

- **场景**: S3b (`crates/vmm/src/memlab/s3_reclaim.rs`, `s3_discard_window_long_lived`)
- **环境**: 见公共环境 (`--release` 构建); 2 个短读者 Worker + 1 个模拟异步 I/O 线程 (在短临界区内见到 `plugged=true` 后递增 `lease` 计数并立即 `quiescent()` + `offline()`, 随后睡眠 100 us 再写块并递减 `lease`); 控制线程连续 200 轮执行 `plugged=true` (等 300 us) -> `plugged=false` -> QSBR 宽限期 -> (`qsbr_lease` 变体额外等待 `lease == 0`) -> `punch_hole` -> 排空后检查 `allocated_bytes() > 0`.
- **观测** (3 次独立 `--release` 运行, 每轮 200 次):

| 变体 | Run 1 重分配轮数 / 200 | Run 2 重分配轮数 / 200 | Run 3 重分配轮数 / 200 | 合计 / 600 |
| :--- | :--- | :--- | :--- | :--- |
| `qsbr_only` | 200 | 200 | 200 | 600 |
| `qsbr_lease` | 0 | 0 | 0 | 0 |

- **结论**:
  - 在存在跨离线态的在途异步 I/O 时, 仅等待 QSBR 宽限期 (`qsbr_only`) 在 600/600 轮中 100% 发生打洞后重分配, 与 TLA+ `QSBRWithLongLived.cfg` 7 步反例完全吻合.
  - 叠加租约等待 (`qsbr_lease`) 后 600/600 轮全部为 0 重分配, 实证 "QSBR + 细粒度租约" 二者缺一不可.
- **影响的问题**: Q5, I7, R1, S3.

## F11: 读者热路径开销与写者屏障延迟对比 (S3c)

- **场景**: S3c (`crates/vmm/src/memlab/s3_reclaim.rs`, `s3_reader_overhead`)
- **环境**: 见公共环境 (`--release` 构建, 192 核 Xeon); 对比 4 种变体 (`static` 静态借用、`arc_swap_load` 即 `ArcSwap::load()`、`arc_clone` 即 `ArcSwap::load_full()` + 写者轮询 `Arc::strong_count(&old) == 1`、`qsbr` 即 `AtomicPtr` load + 每轮 `SeqCst` `quiescent()`), Worker 数 `W in {1, 4, 16}`, 每组合运行 200 ms, 写者每 1 ms 发布一次新视图; 每 Worker 写自身 128B 对齐的独占 `u64` 消除伪共享.
- **观测** (3 次独立 `--release` 运行, 读者中位数 `ns/iter` 与写者屏障 `med / p99 us`):

| 变体 | `W` | Run 1 读 (ns) / 写 (us) | Run 2 读 (ns) / 写 (us) | Run 3 读 (ns) / 写 (us) |
| :--- | :--- | :--- | :--- | :--- |
| `static` | 1 | 0.19 / n/a | 0.19 / n/a | 0.19 / n/a |
| `static` | 4 | 0.19 / n/a | 0.19 / n/a | 0.19 / n/a |
| `static` | 16 | 0.19 / n/a | 0.19 / n/a | 0.19 / n/a |
| `arc_swap_load` | 1 | 13.42 / n/a | 13.41 / n/a | 13.44 / n/a |
| `arc_swap_load` | 4 | 13.42 / n/a | 13.42 / n/a | 13.44 / n/a |
| `arc_swap_load` | 16 | 13.45 / n/a | 13.45 / n/a | 13.45 / n/a |
| `arc_clone` | 1 | 20.90 / 0.1, 0.2 | 21.87 / 0.1, 0.2 | 20.91 / 0.1, 0.2 |
| `arc_clone` | 4 | 414.96 / 0.1, 0.2 | 354.53 / 0.1, 0.2 | 389.68 / 0.1, 0.2 |
| `arc_clone` | 16 | 1929.26 / 0.1, 0.1 | 1809.91 / 0.1, 0.2 | 1765.95 / 0.1, 1.7 |
| `qsbr` | 1 | 8.08 / 0.8, 1.5 | 8.08 / 0.4, 1.1 | 8.08 / 0.7, 1.1 |
| `qsbr` | 4 | 8.08 / 0.9, 6.8 | 8.08 / 0.9, 1.4 | 8.08 / 1.4, 2.1 |
| `qsbr` | 16 | 8.14 / 1.8, 12.8 | 8.09 / 2.0, 4.5 | 8.08 / 1.9, 3.9 |

- **结论**:
  - `arc_clone` (唯一能用 `Arc` 拼出 P3 屏障的变体) 因多线程争用同一引用计数缓存行, 随 Worker 扩至 4 / 16 核出现剧烈扩展退化 (`20.9 -> 355~415 -> 1766~1929 ns/iter`, 16 核放大近 90 倍).
  - `arc_swap_load` 扩展平稳 (`13.41~13.45 ns/iter`), 但不提供写者可等待的 P3 屏障.
  - `qsbr` 即使在本原型中每次单字写入都执行全序 `SeqCst` `quiescent()`, 读开销仍稳定在 `8.08~8.14 ns/iter` (1/4/16 核完全平坦、低于 `arc_swap_load`, 且在 16 核下比 `arc_clone` 快约 220 倍), 同时提供微秒级写者 P3 屏障 (`med = 0.4~2.0 us`, `p99 = 1.1~12.8 us`). 推断: 真实设备 Worker 每批事件循环才上报一次静止点且可优化内存序, 摊薄到单次内存访问的读开销将进一步贴近 `static`.
- **影响的问题**: Q5, D1, S3.

## F12: 离线阻塞读者不拖延 QSBR, 临界区内卡住可被看门狗检出 (S3d)

- **场景**: S3d (`crates/vmm/src/memlab/s3_reclaim.rs`, `s3_stuck_reader`)
- **环境**: 见公共环境 (`--release` 构建); 情况 A 为读者 `offline()` 后睡眠 200 ms, 写者测宽限期耗时 (断言 `< 50 ms`); 情况 B 为读者 `online()` 后不调用 `quiescent()` 直接睡眠 200 ms 再释放, 写者以 50 ms 看门狗检查 `poll` 错误列表并继续等待完成.
- **观测** (3 次独立 `--release` 运行):

| 情况 | Run 1 宽限期 (ms) / `lagging` | Run 2 宽限期 (ms) / `lagging` | Run 3 宽限期 (ms) / `lagging` |
| :--- | :--- | :--- | :--- |
| `offline_blocked` | 0.000 / `[]` | 0.000 / `[]` | 0.000 / `[]` |
| `stuck_in_cs` | 200.05 / `[0]` | 200.05 / `[0]` | 200.05 / `[0]` |

- **结论**:
  - 处于离线态 (如 vCPU 在 `KVM_RUN` 或 Worker 阻塞在 `epoll` / `io_uring`) 的读者完全不拖延宽限期 (亚微秒级立即通过).
  - 违约在短临界区内卡住的读者会拖住宽限期至其退出 (约 200 ms), 但 `Qsbr::poll` 在 50 ms 看门狗处精确返回滞后槽位 `[0]`, 验证了 §8 的可诊断故障边界.
- **影响的问题**: Q5, D1, S3.

## F13: 经纯层 diff 的运行期热插与 virtio-mem retire (S2)

- **场景**: S2 (`crates/vmm/src/memlab/s2_hotplug.rs`, `s2_hot_add_region_via_pure_diff` 与 `s2_virtio_mem_plug_then_retire`)
- **环境**: 见公共环境 (debug 模式 `cargo test -p vmm memlab::s2 -- --nocapture --test-threads=1`); 试验台由 `crates/memory` 纯决策层 (`MemoryMap`、`project_memslots`、`diff_memslots`、`validate_virtio_mem_config`、`retire::begin/step`) 驱动, `Lab` 禁用 `KVM_X86_QUIRK_SLOT_ZAP_ALL` 并通过单线程解释器 `Interp` 驱动 32 位平坦保护模式 guest.
- **观测**:
  - **`s2_hot_add_region_via_pure_diff` (运行期热插 2 MiB DIMM `[4 MiB, 6 MiB)`)**:
    - 热插前 guest 读 GPA `0x40_0000` 触发 MMIO exit, 返回哨兵值 `0x5e5e_5e5e` (`mmio_exits = 1`).
    - 经 `diff_memslots` 产出 `deletes = []`, `creates = [(slot 1, [4 MiB, 6 MiB))]`, 应用 diff 并由宿主先写入 `0xc0ff_ee00` 后, guest 读回 `0xc0ff_ee00`, `mmio_exits` 保持为 `1` (未新增陷入).
  - **`s2_virtio_mem_plug_then_retire` (`virtio-mem` `[8 MiB, 16 MiB)`, `block = slot = 2 MiB`, 激活并 retire 槽 1 `[10 MiB, 12 MiB)`)**:
    - 激活槽 1 后 guest 写入并读回 `0xdead_beef` (`mmio_exits = 0`, `pread_u32 = 0xdead_beef`), retire 前 `allocated_bytes = 8192` (代码页 + 槽 1 数据页).
    - 依 `retire::begin` / `retire::step` 顺序执行 `PublishWithout` -> `Revoke(Kvm)` (`delete_memslot`) -> `StartGracePeriod` (`GracePeriodPassed`) -> `PollLeases` (`LeasesDrained`) -> `CommitDiscard` (`punch_hole` + 释放 slot ID) -> `ReplyCompleted`, 状态收敛到 `Completed`.
    - retire 后 `allocated_bytes = 4096` (下降 4096 字节), guest 再次读 GPA `0x00a0_0000` 返回哨兵值 `0x5e5e_5e5e` (`mmio_exits = 1`, `Trap` 语义), 宿主预留 VA 仍保持映射 (`read_u32 = 0`, 无 SIGSEGV), `project_memslots` 仅剩启动槽 0.
- **结论**: `crates/memory` 纯决策层的不可变 `MemoryMap`、投影/diff 与 `retire` 状态机可在不依赖 OS/KVM 的前提下完整驱动运行期热插与 `virtio-mem` 块级撤销 (含提交点后释放 memslot ID 与预留 VA 不 `munmap` 约束).
- **影响的问题**: Q5, Q6, Q7, I2, I4, S2.

## 尚未探测

以下 S6 / S8 相关项留待后续补充:
- KVM 指令模拟路径访问处于 `KVM_MEMSLOT_INVALID` 状态的 memslot 时的行为 (S8);
- 真正的 `FOLL_PIN | FOLL_LONGTERM` 长期固定 (如 `io_uring` registered buffer 或 VFIO) 与打洞的交互 (S6);
- 接入 VFIO 后, `virtio-mem` unplug 时 "先丢弃后 DMA unmap" 与 "先 DMA unmap 后丢弃" 的实测对比 (S6).

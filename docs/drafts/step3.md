# Step 3 工作草案: virtio-pci

> 状态: 执行中, 已审 (2026-12-21). 本文只记范围, 步骤, 验收与决策; 设计依据在 `pci.md`, `virtio.md`, `lifecycle-concurrency.md` (下称 LC) 和 `slow-exit.md`, 不在此重复. 完成后像 Step 2 一样删除, 结论并入上述文档.

## 1. 目标与范围

**目标**: guest 能从 virtio-blk 启动根文件系统, 能用 virtio-console, 这两种设备在总线 0 与根端口之后都能工作, 并且带设备的 VM 能正确停机, 暂停与恢复.

**不做**:

- 热插拔, 直通, 64 位 MMIO 窗口, 多 segment, PCIe switch.
- 0xcf8/0xcfc, INTx, virtio legacy 与 transitional 接口.
- 多队列, packed ring, vIOMMU, `io_uring` (见 §4 Q1).
- 快照. 但设备状态从一开始就与宿主资源分开存放, 以便以后导出.

## 2. 三个贯穿全程的做法

### 2.1 整体投影再求差, 不逐次上报变化

guest 可以改 BAR, `MSE`, 桥窗口, 总线号, MSI-X 表项. 逐个推断每次写影响了什么容易遗漏, 有了根端口后更是如此. 改为与 memslot 相同的做法 (`project_memslots` / `diff_memslots`):

```text
配置写 -> 新的 PCI 树 -> project(树) = 应有的 {MMIO 路由, ioeventfd, irqfd, GSI 路由}
       -> diff(已生效的, 应有的) -> 先撤销后建立 -> 应答 vCPU
```

- `project` 与 `diff` 是纯函数. "已生效的" 由外壳记录, 只在 ioctl 成功后更新.
- 只有可能影响投影的写才重新计算, 普通寄存器读写不走这条路.
- 步骤 2 已按此实现中断部分, 见 `pci.md` §3.

### 2.2 慢路径总是正确的, ioeventfd 只是加速

门铃落到 `vmm-main` 时, 由它写同一个队列 eventfd. 因此:

- 可以先只做慢路径, 跑通后再加 ioeventfd.
- `KVM_IOEVENTFD` 注册失败不是设备故障. 这时记一条日志, 该门铃继续走慢路径. guest 把两个设备的 BAR 设到同一地址时, 投影只保留应答的那一个, 不会触发内核的 `EEXIST`.

### 2.3 BAR 地址由 guest 分配, 不是分配记录

我们没有固件, Linux 会自己给 BAR 和桥窗口分配地址 (`pci.md` §6 的试验已证实). 所以 VMM 只划定窗口, BAR 地址是设备寄存器的一部分, 随设备状态保存, 不进 GPA 账本. 仍由 VMM 分配并记录的是: 设备路径, GSI.

地址布局 (32 位空洞 `0xc000_0000..4 GiB` 之内):

| 区间 | 用途 |
| :--- | :--- |
| `0xc000_0000..0xe000_0000` | 32 位 MMIO 窗口, 512 MiB, 写入主桥 `_CRS` |
| `0xe000_0000..0xf000_0000` | ECAM 预留 256 MiB; MCFG 与 `PNP0C02` 只声明实际的总线数 |

## 3. 步骤

每步可独立合入, 合入后系统可运行.

### 步骤 0: slow exit 计数 (已完成)

`slow-exit.md` §6.1 的第 3 项. `vmm-main` 按类别 (串口, i8042, 未认领, 以后加上 ECAM 与 BAR) 统计次数, 总处理耗时与单次最长耗时; vCPU 统计自己等待的时间, 退出时上报. 停机时打一条 info 日志.

- **验收**: 真实内核启动后日志中有各类计数. 之后每步都据此核对 §6.3 的 5% 条件.

### 步骤 1: 总线 0 与 ECAM (已完成)

- `primitive`: 增加 `DevFn` 与 `Bdf`. `FunctionPath` 等到有东西需要用它标识时再加 (步骤 4).
- 新 crate `pci`: ECAM 地址解码, 配置空间与逐寄存器写掩码, 主桥.
- ACPI: MCFG; DSDT 中的主桥 (`PNP0A08`, `_CRS`) 与 `PNP0C02` 保留区.
- `memory.rs` 的 32 位空洞按 §2.3 拆成几段登记.
- **验收**: Linux 日志中出现 ECAM 被接受和 `0000:00:00.0`; ECAM 解码与写掩码有 Kani 证明; 任意偏移与宽度的访问不 panic (性质测试).
- **结果**: 枚举主桥产生 130 次 ECAM 访问, 与试验中的 112 + 18 一致.

### 步骤 2: BAR 与 MSI-X (已完成)

- `pci`: BAR (含探测大小与 64 位拆写), MSI-X 表与 PBA, 能力链表.
- `vmm`: §2.1 的投影与求差, GSI 分配, `KVM_SET_GSI_ROUTING`, irqfd 的绑定与解绑. 提交路由时必须带上 PIC 与 IOAPIC 的默认路由, 否则 `ttyS0` 中断会丢.
- **屏蔽期间的中断**: 解绑 irqfd 后, 中断积在 eventfd 里. 内核源码显示重新绑定时会自动补发, 解绑时会清零计数 (`virt/kvm/eventfd.c`), 所以不需要额外的 `KVM_SIGNAL_MSI`, 否则会重复注入. KVM 测试已确认.
- **验收**: 性质测试证明任意写序列后, 逐次求差的结果等于从头投影的结果, 且撤销先于建立; KVM 测试覆盖屏蔽, 解除屏蔽与补发.
- **结果**: 验收项都已通过. 还没有设备使用它们, 真实 guest 的验证在步骤 3. 总线 0 上的设备号已足以标识 function, `FunctionPath` 推迟到步骤 4.

### 步骤 3: virtio-blk (本步最大, 分三次提交)

1. **传输层与队列** (已完成, 见 `virtio.md` §1): 新 crate `virtio`: 寄存器布局, 特性协商, 复位; `memory` 补上供 `virtio-queue` 使用的短视图 `ShortView`.
2. **块设备与 Worker** (已完成, 见 `virtio.md` §2-§3): 每个设备一个常驻线程, 建机时创建. 读, 写, flush, 取序列号; 门铃先走慢路径. `AddDisk` 从此可用, `root` 磁盘自动加上 `root=/dev/vd<字母>`, 字母由它在列表中的位置决定.
3. **ioeventfd** (已完成, 见 `pci.md` §2).

结果 (Linux 7.4-rc5, 2 vCPU):

- guest 反复写盘并 `fsync` 约 8 秒, BAR 访问的 slow exit 从 52556 次降到 86 次, 与 I/O 量无关.
- 安静启动, 读写 3 MiB 后重启, 共约 400 ms, 其中 slow exit 等待 8.5 ms (约 2%), 低于 `slow-exit.md` §6.3 的 5%.

本步必须同时处理的生命周期问题:

- **停机**: `Executor` 增加 Worker. 只有 Worker 也退出后才能释放 guest 内存 (C8), 所以不能留到步骤 6.
- **暂停**: 步骤 6 之前, 带 virtio 设备的 VM 收到 `PauseVm` 一律答复 `Unsupported`. 否则会出现 "已暂停但磁盘仍在写内存".
- **故障隔离**: Worker panic 或后端出错只让该设备故障, VM 继续运行.
- **验收**: 从真实 ext4 根文件系统启动并读写, 宿主侧能看到写入的内容; 描述符链畸形 (成环, 越界, 长度为 0) 时设备报错而 VMM 不受影响; I/O 进行中停机能按时完成.

### 步骤 4: 根端口 (已完成)

- `pci`: Type 1 配置空间, 总线号, 两个内存窗口, Secondary Bus Reset, PCIe 能力中的端口类型与链路状态.
- 解码与投影改为经过桥 (`pci.md` §5.2-§5.3). MCFG 与 `_CRS` 的总线数随根端口数变化.
- **验收**: 同一个 ext4 启动测试把磁盘放在根端口之后也能通过; 总线号重复, 倒置或为 0 时解码仍有确定结果 (Kani); guest 执行 `remove` 再 `rescan` 后磁盘可再次使用; 复测 `slow-exit.md` §3.6 的表.
- **结果**: 验收项都已通过, 见 `pci.md` §5.4. 每个带磁盘的端口使启动多约 4 ms.

### 步骤 5: virtio-console

- 单端口, 收发各一个队列, 输出复用现有的 `console` 线程, 缓冲满时丢弃 (`console.md` §2.1). 数据通道用途的无损模式不在本步.
- 收包队列是 "等待事件" 类 I/O (LC §3.4), 停靠时要能取消, 正好为步骤 6 提供第二种 Worker.
- **验收**: `console=hvc0` 能登录 shell; 宿主不读 stdout 时 VM 照常运行.

### 步骤 6: 带设备的暂停与恢复

- 先写规约第 2 步 (`docs/specs/lifecycle/README.md` §7), 再实现 Worker 停靠, 然后去掉步骤 3 中对 `PauseVm` 的限制.
- 这符合 "Worker 规约放在 virtio 之后": 设备都已存在, 但在规约通过之前不开放暂停.
- **验收**: TLC 正例无错, 负例给出预期反例; 持续读写磁盘时反复暂停与恢复, 数据校验一致, 暂停期间 guest 内存不变.

## 4. 已决问题 (2026-12-21)

- **Q1. 块设备用同步 I/O**: Worker 直接调用 `preadv` / `pwritev` / `fdatasync`. 它是独立线程, 阻塞它不影响 `vmm-main`. 代价是每个磁盘同一时刻只处理一个请求, 队列深度大时吞吐明显较低. 以后加入 `io_uring`, 由每个磁盘的配置项 `io_engine` 选择; 在只有一种实现时不加这个配置项. 接口按 `memory.md` §7.3 只接收租约, 所以更换引擎不影响设备逻辑.
- **Q2. AML 用 `acpi_tables` 编码** (0.2.1, 依赖只有 `zerocopy`), 只用它的 `aml` 模块. 热插拔里程碑需要的 `Method`, `Notify` 和字段操作它都有. 现有的 FADT 与 MADT 代码不动. 规划中的独立 `acpi` crate 暂不拆: 目前只有 `vmm` 一个使用者, 拆分带不来新的约束. 上游不能满足需要时, clone 到本地并用 `[patch.crates-io]` 换成修改版; 对 `vm-memory` 也是如此.
- **Q3. API 暂不暴露根端口**: 基线中没有设备必须放在根端口之后. 只在内部的 `MachineSpec` 中提供放置位置, 由测试使用, 到热插拔时再根据真实需求设计 API.

## 5. 风险

- **步骤 3 过大.** 若第 1, 2 次提交仍难审, 把传输层单独作为一步, 用测试驱动代替真实 guest 验收.
- **打开磁盘文件可能挂起** (如 NFS). 它发生在建机时, guest 尚未运行, 但期间 `vmm-main` 不响应请求. 基线接受, 与读取内核镜像的现状相同.
- **自动化测试需要能读写磁盘的用户态程序.** 计划用 `mkfs.ext4 -d` 现场生成镜像, 内含一个静态小程序作为 init; 缺少工具时 `make check` 失败而不是跳过.

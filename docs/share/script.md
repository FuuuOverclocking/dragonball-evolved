# Dragonball Evolved 分享脚本

> 形式: 克制学术风 PDF Slide (9 页骨架) + VS Code 实机演示 + `memory-design.html` (内存主菜)
> 节奏建议 (按 45~50 分钟计): 开场定调 4 min -> 实机演示 & 外壳 10 min -> 骨架铺垫 (crates & 生命周期) 4 min -> 破题 (CLH `ArcSwap` 与能力差, 3 页) 5 min -> 内存设施三幕 25 min

---

## [Slide 1] 封面

- 画面:
  - 主标题: `Dragonball` (和谐炭灰) **`Evolved`** (深青绿粗体)
  - 副标题: `VMM 架构 & 内存子系统`
  - 右下角: `2026/12`
- 开场白:
  - greeting
  - 带来我个人的 VMM 研究项目: `dragonball-evolved`.
  - 当前在 AI 的帮助下, 许多团队都有能力 fork 一个 Firecracker 或者 Cloud Hypervisor, 在它们基础上研发; 那么我们有没有机会做出一些真正有差异、独特、不一样的东西?

---

## [Slide 2] What does "Evolved" mean?

- 画面:
  - 左栏四条核心原则:
    - **Beyond "C-style Rust"**: 告别 `Arc<Mutex<T>>` 与隐式约定
    - **Functional Core**: 决策与副作用隔离, 不可变数据与精确可重放
    - **Capability & Typestate**: 用类型和所有权证明权限与时序
    - **Formal Verification**: 从 "测不出 Bug" 走向 "证明不会错"
  - 右栏架构图: `Async Runtime (壳)` <-> `Events / Facts` & `Effects / Plans` <-> `Pure Functional Core (核)` <-> `Formal Verification (TLA+ / Invariants)`
- 旁白:
  - 既然大家都在用 Rust 写 VMM, 那 Dragonball Evolved 里的 "Evolved" 到底进化了什么?
  - 第一代 Rust VMM —— 像 Firecracker、CLH —— 最大的贡献是带来了内存安全, 但在架构范式上, 它们很大程度还是 "用 Rust 写出来的传统面向对象 VMM": 到处是 `Arc<Mutex<>>`, 状态机时序靠人肉约定和运行时 `if` 判断去防.
  - 我们想探索的是, 能不能把 Rust 的表达力、现代系统编程的方法真正用透:
    1. **函数式思维**: 把纯决策和脏副作用彻底剥开, 数据尽量不可变;
    2. **Capability-based 和类型系统**: 把权限、生命周期、状态机顺序直接编码进类型里, 错的代码根本编译不过;
    3. **形式化验证**: 当你把系统核心收敛得足够干净之后, 形式化验证就不再是学术玩具, 而是可以真正用来兜底复杂并发协议的工程武器.
- 过渡 (切出 Slide -> VS Code / 终端):
  - 今天这次分享的重头戏是 VMM 里最棘手的内存设施抽象. 不过光讲理念太抽象了 —— 先把 PPT 放一边, 我们直接看看现在的项目长什么样、跑一台真实 VM 起来, 顺便带大家看一眼右图里这个 "外壳" 藏了哪些有意思的东西.

---

## [现场演示 · VS Code & 终端] 项目现状与实机启动 (~5 min)

- VM 启动演示
  - ll dist/, 一个非常小的 vmm 和它的符号
  - toml 字段悬停, toml 输入 "logger." 自动弹出提示, 怎么实现的? 一会再说
  - 启动后, lscpu  free  lsirq  top  ip
  - 查看 log, 第一行展示首尾, 然后 reboot -f
- 查看 AGENTS.md
  - 其实 .references/ 这个目录是我在写这个项目想到的, 后面才带回 rund, 可以看到代码全部参考来自开源项目, 没有闭源的部分
  - 代码品味 + 可验证性 把整个项目的基调定下来了

---

## [Slide 3 -> VS Code] 进程外壳中一些有意思的东西 (~5 min)

- Slide 3 画面 (简短导航页, 讲完要点立刻切回 VS Code):
  - **`api` 契约层**: 请求-响应编译期一一绑定 · 类 HTTP 通道直传 `fd` · 注释即 Schema
  - **`logger` / `logger-backend`**: 自动限流 · 异步日志 · `async-signal-safe` crash 日志

- 进程外壳中一些有意思的东西 (slide 有简短介绍, 主要仍在 vscode 中)
  - api/
    - 当你打开 api/src/lib.rs 你期望看到什么? 答案就是全部的 api 定义
    - 你会注意到 请求和响应 类型是一一对应的, 事实确实如此, (转到 main.rs, 取消注释) 当你发出某个类型的请求时,
      收到的响应已经被编译时限死了, 根本没有机会摸到其他类型, 也不存在运行时判断
    - 那么刚才 VM 配置文件的提示又是怎么回事呢
      - make schema-export, 写的注释直接变成用户 SDK 和配置文件的说明
      - make schema-verify
    - 还没完, HandoverState 有一个奇怪的 fd_in: resp; 没错, 我们乍一看完全兼容 HTTP, 其实你在 request/response 里可以直接传 fd
    - 这些是怎么实现的呢? 我们在代码里藏了很多黑科技, 感兴趣可以自己看
  - logger 自动限流; logger-backend 异步日志和 async signal safe 的 crash 日志 (不展开)

- 过渡 (回到 Slide):
  - 外壳看完了, 马上进入今天的正题 —— 内存设施. 不过在钻进内存之前, 我们用 3 页快速铺垫一下整个项目的骨架: `crates` 怎么拆、以及 VMM 生命周期长什么样.

---

## [Slide 4] Crates 目录规划 (~1.5 min)

- 画面:
  - 严格导入 `docs/crates.md` 第 5 节: 左侧 `crates/` 目录树, 右侧 `vmm/src/` 目录树 (无多余说明栏).
- 旁白:
  - 很多 Rust 项目喜欢按硬件名词拆出几十个碎 crate, 最后循环依赖或者满屏 trait glue. 我们只有一条原则: **只为在编译期借 Cargo 物理锁死一条架构红线时才拆 crate**, 比如 `primitive` 零 I/O、`memory`/`pci`/`acpi`/`virtio` 绝不依赖 `kvm-ioctls`、`api` 纯叶子契约隔离.

---

## [Slide 5] Workspace 依赖图 (~1 min)

- 画面:
  - 自上而下五层有向无环图 (圆角矩形 + 光滑贝塞尔曲线, 呼应 Slide 2 的 "壳 + 核"):
    - 入口与工具: `dragonball-evolved`, `api-schema`
    - 唯一 KVM Owner 与外壳组件: `vmm`, `logger-backend`, `hyper-uds`
    - 上层领域: `acpi`, `virtio`, `seccomp`
    - 下层领域: `pci`, `memory`
    - 纯叶子层: `primitive`, `api` (虚线为边界转换依赖), `logger`
- 旁白:
  - 所有箭头严格朝下: 全仓只有 `vmm` 能碰 `kvm-ioctls`, 只有根包能碰 `logger-backend`, `primitive` 和 `api` 是干净的叶子.

---

## [Slide 6] VMM 生命周期 (~1.5 min)

- 画面:
  - 严谨的嵌套状态机: 左侧起点 -> `Configuring(..)` / `Importing(..)`、`Stopping(..)` (`AllExited`) -> 终点, 以及多状态故障收敛的 `ErrorHeld(..)` (一致性 / 正确性无法保证); 右侧 `Vmm::Owned(..)` 内含 `Guest::Paused(..)` (`AllParked + Frozen`)、`Guest::Running(..)` 与 `Guest::Busy(..)` (`pausing / resuming / capturing / cpu plugging ...`).
- 旁白与搭桥 (切入内存主菜):
  - 用 typestate 和不可伪造的零大小证明令牌把冷启动、导入、暂停、停机的顺序锁死之后, 下一个绕不开的问题立刻浮现出来:
  - VMM 运行期最复杂的动态能力 -- **热插拔 (`virtio-mem` / DIMM / `pmem`)、设备直通 (VFIO)、共享内存窗口、热迁移脏页跟踪** -- 最终都会撞在同一个核心上: **多条并发路径如何安全地演进和撤销 guest 内存?**

---

## [Slide 7] 破题 (1/3): 为什么 CLH 的 `remove_region` 是 0 调用? (~2 min)

- 画面 (素材详见 `docs/share/clh-arcswap-notes.md`):
  - 源码事实: `GuestMemory::remove_region` 已实现但全仓生产代码 **0 调用** (`_EJ0` 无法卸载内存).
  - 机制图解: `GuestMemory (ArcSwap)` 内含 `Region A (Boot RAM)` 与 `Region B (待拔除, 已闲置)`; 右上 `virtio-blk` 异步读写 `Region A` 时通过 `mem.memory().into_inner()` 抓走**整表 `Arc`** 连带锁死 `B`; 右下控制面调用 `remove_region(B)` 时 `ArcSwap::replace` 立即返回 (无排空屏障), 慢 I/O 结束后在**数据面线程** `Drop` 中阻塞删槽.
- 旁白:
  - 先看业界最常被拿来参考的现代 Rust VMM -- Cloud Hypervisor. 它用 `ArcSwap` 包了一层 `GuestRegionCollection`, 看起来很 Rust、很无锁.
  - 但翻开它的源码会发现一个反常的事实: 它完整写好了 `GuestMemory::remove_region`, 可全仓 20 万行生产代码里居然是 **0 调用**! 当正常 Linux guest 触发 ACPI `_EJ0` 拔内存时, 它只能打一行日志 "不支持".
  - 为什么写好了不敢调? 假设 guest 早就把区域 B 卸载干净了, 上面一笔 I/O 都没有; 与此同时 `virtio-blk` 正在对**普通启动内存 A** 做一次正常的异步 `io_uring` 读写.
  - 看右上角: `virtio-blk` 哪怕只碰 A, 它提交异步 I/O 时调 `.into_inner()` 抓走的是**整张内存表的 `Arc`**, 把毫不相干的 B 也一起锁死了.
  - 这时控制面调 `remove_region(B)`: `ArcSwap::replace` 根本没有等待屏障, 立刻返回并同步把 VFIO 卸了; 但 KVM 删槽绑在 `GuestRegion::drop` 上 -- 控制面完全不知道 B 什么时候真正卸完; 等几百毫秒后 A 的慢盘 I/O 结束, **`virtio-blk` 数据面线程**刚好释放最后一份 `Arc`, 当场在磁盘 I/O 线程里同步阻塞跑内核 SRCU 删槽!

---

## [Slide 8] 破题 (2/3): 缺失排空屏障造成的架构两难 (~1.5 min)

- 画面:
  - 左侧起点 `需要动态增删的内存区域 (DIMM / pmem / DAX)` 分叉出两条死路:
    1. **放进 `GuestMemory` -- 只增不减, 退不出来**: 整表 `Arc` 被无关慢 I/O 锁死; 若改用单区 `Arc::clone` 轮询计数, 16 核争用退化 **90x**.
    2. **游离在 `GuestMemory` 外 -- 视图割裂 (如 `virtio-pmem`)**: 私有持有 `GuestRegion` 仅在整设备热拔时 `Drop`; 仅有 KVM memslot, 对 `blk` / `net` / VFIO **完全不可见**.
- 旁白:
  - 也许有人会问: 把 `Arc` 拆成每个区域一根、写者轮询 `strong_count == 1` 当屏障行不行? 我们在 192 核机器上实测过, 读热路径抢同一根原子计数缓存行, 16 核下直接退化 **90 倍**.
  - 结果就是 CLH 被逼进了一个死结: **进了 `GuestMemory` 就永远退不出来; 想退得出来就绝不能进 `GuestMemory`**.
  - 最典型的例子就是 `virtio-pmem`: 为了支持热拔, CLH 不敢把它放进 `GuestMemory`, 只能私有藏在 `Pmem` 结构体里. 代价是什么? 只有 vCPU 能读写它, 其他所有模拟设备和 VFIO 根本不认识这段 GPA!

---

## [Slide 9] 破题 (3/3): 相对于 QEMU 的真实能力差 (~1.5 min)

- 画面 (极简列表):
  - **区域级内存热拔缺失** -- 无 ACPI DIMM 热拔, 无法运行期归还 `hugetlbfs` 大页
  - **`virtio-mem` 动态分槽缺失** -- 单一大槽永驻, 空槽长期背负 KVM 元数据税
  - **`virtio-pmem` 零拷贝断裂** -- DAX 映射无法向 `net` / `blk` / VFIO 直接发起 DMA
  - **动态共享内存窗口缺失** -- `virtio-fs` DAX 被移除, 无 `SHMEM_MAP` 与 GPU blob
  - **`virtio-iommu` 撤销无排空** -- 模拟设备在途 `io_uring` 缺乏细粒度租约保护
- 旁白与过渡 (切浏览器打开 `docs/share/memory-design.html`):
  - 这不是一两个边角 bug, 而是地基上少了一道排空屏障, 让 CLH 相对于拥有 RCU + 引用计数屏障的 QEMU 产生了**一整排真实的能力差**: 大页配额退不回去、`virtio-mem` 做不了动态分槽、`pmem` DAX 做不了网络/磁盘零拷贝、`virtio-fs` DAX 被迫直接砍掉.
  - 所以在 Dragonball Evolved 里, 我们决定在基线期就把这块地基彻底打对. 接下来切到浏览器 (`memory-design.html`), 看我们如何从第一性原理出发, 用**类型驱动 + 轻量 QSBR 与细粒度租约 + 纯函数撤销协议 + TLA+ 模型检查**一次性解开这个死结.

---

## [切浏览器 · `memory-design.html`] 内存设施: 类型驱动建模 (~25 min)

> 演讲速查导航 (与 `docs/share/memory-design.html` 三幕严格对齐)

1. **第一幕 · 问题**: 为什么静态内存很容易, 动态内存很危险 (`第 1 节 · 谁在看着 guest 内存`)
2. **第二幕 · 设计 (五条决定架构走向的核心洞见)**:
   - 洞见一: 一个事实来源, 其余都是投影
   - 洞见二: 先拆问题 (P1 发布 / P2 生命周期 / P3 排空屏障), 再选机制
   - 洞见三: 短读者用宽限期 (QSBR), 长读者用租约 (`LeaseTable`)
   - 洞见四: 一个统一的撤销协议, 决策写成纯函数 (提交点前后可无损回滚)
   - 洞见五: 宿主安全与 guest 语义分层
3. **第三幕 · 我们如何确信它是对的**:
   - 方法论: 调研 -> 内核探测 -> 形式化规约 -> 实测
   - TLA+ 穷举所有交错 (包括故意构造的坏方案)
   - 高潮: 实现时我们差点犯的错
   - 让编译器替我们记住协议 (`GracePeriodPassed` -> `LeasesDrained`, `GuestWriteLease`)
   - 验证地图、诚实的局限与五条可带走的经验

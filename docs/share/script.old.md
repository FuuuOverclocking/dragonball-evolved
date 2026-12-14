
---

封面

Dragonball Evolved (第一个单词和谐色, 后半单词颜色有科技感, 粗体)

开场白:
- greeting
- 今天的分享给大家带来我个人的 vmm 研究项目: dragonball-evolved
- 当前在 AI 的帮助下, 许多团队都有能力 fork 一个 firecracker 或者 clh, 在它们基础上研发, 那么我们有没有机会能做出些真正有差异, 独特, 不一样的东西. 今天的分享想展示一下我最近的探索.

---

What does "Evolved" mean?

• Beyond "C-style Rust": 告别 Arc<Mutex<T>> 与隐式约定
• Functional Core: 决策与副作用隔离, 不可变数据与精确可重放
• Capability & Typestate: 用类型和所有权证明权限与时序
• Formal Verification: 从 "测不出 Bug" 走向 "证明不会错"

图形: Async Runtime (壳) + Pure Functional Core

旁白:
• 既然大家都在用 Rust 写 VMM, 那 Dragonball Evolved 里的 'Evolved' 到底进化了什么?
• 我觉得第一代 Rust VMM —— 像 Firecracker、CLH —— 最大的贡献是带来了内存安全, 但在架构范式上, 它们很大程度还是 '用 Rust 写出来的传统面向对象 VMM': 到处是 Arc<Mutex<>>, 状态机时序靠人肉约定和运行时 if 判断去防.
• 我们想探索的是, 能不能把现代系统编程的方法真正用透, 发挥出 Rust 的最大威力:
第一, 函数式思维, 把纯决策和脏副作用彻底剥开, 数据尽量不可变;
第二, Capability-based 和类型系统, 把权限、生命周期、状态机顺序直接编码进类型里, 错的代码根本编译不过;
第三, 也是最关键的 —— 当你把系统核心收敛得足够干净之后, 形式化验证就不再是学术玩具, 而是可以真正用来兜底复杂并发协议的工程武器.
• (过渡到第 3 页) 今天这次分享的重头戏是 VMM 里最棘手的内存设施抽象. 不过光讲理念太抽象了 —— 先把
  PPT 放一边, 我们直接看看现在的项目长什么样、跑一台真实 VM 起来, 顺便带大家看一眼这个 '外壳' 里藏了哪些有意思的东西.

---

- 今天这次分享我们会以内存的相关设施为切入点, 重点介绍一下, 不过先让我们从项目的现状开始 (离开 slide)
  - VM 启动演示
    - ll dist/, 一个非常小的 vmm 和它的符号
    - toml 字段悬停, toml 输入 "logger." 自动弹出提示, 怎么实现的? 一会再说
    - 启动后, lscpu  free  lsirq  top  ip
    - 查看 log, 第一行展示首尾, 然后 reboot -f
  - 查看 AGENTS.md
    - 其实 .references/ 这个目录是我在写这个项目想到的, 后面才带回 rund, 可以看到代码全部参考来自开源项目, 没有闭源的部分
    - 代码品味这一节把整个项目的基调定下来了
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
- 马上进入正题了, 不过让我们再铺垫一下
- crates
  - 目录规划 (一页)
  - 依赖图 (一页)
- VMM 生命周期 (一页)
- 内存设施: 类型驱动建模

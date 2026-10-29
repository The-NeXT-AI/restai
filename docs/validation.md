# 本机验证记录

日期：2026-10-16。环境：Darwin arm64，rustc 1.95.0。

## 初始化阶段实际运行记录（优化前）

- `cargo fmt --all -- --check`
- `cargo test --offline --locked --all-targets`：50 个测试通过（核心 12，HTTP 集成 18，协议 20）；示例目标也参与编译。
- `cargo clippy --offline --locked --all-targets -- -D warnings`
- `cargo build --offline --locked --bins --examples`
- `python3 scripts/smoke.py`：独立端口、禁用客户端环境代理，实际启动双 worker；验证普通响应/SSE、用户插件两类改写、SIGTERM 优雅退出；退出时清理自己创建的子进程。
- 默认配置和 Gemini 示例配置的 CLI `--check`。
- `cargo run --offline --locked --release --example codec_bench -- 1000000`。

初始化阶段的一次 codec 运行输出：

```text
events=1000000 elapsed=0.141s events/s=7112158 MiB/s=481.6
```

这只是单次本机固定小事件的 SSE 解析微基准；另一轮运行耗时 0.233 秒，体现测量波动。不可解释为代理吞吐、p99 延迟、TLS 性能或与 NGINX 性能等价。

## 没有声称通过的项目

- 未使用真实 API 密钥调用 OpenAI/Anthropic/Gemini，未发生模型计费。
- 未在 Linux 主机执行 epoll 路径；Linux/macOS CI 工作流当时已定义，后续已补 Windows；本次没有远端 CI 结果。
- 未测试 Rust 1.88 工具链；当前编译验证用 1.95.0。
- 未做长时间 soak、真实网络慢读者压测、全网关 RSS/分配 profiling 或与 NGINX 的同机对比。
- 没有热重载、动态二进制插件、下游 TLS/HTTP2 或内核 splice/sendfile 实现。

协议支持公共文本/工具及 [reasoning.md](reasoning.md) 明列的思考子集；不可映射的签名/加密状态、cache 等供应商语义不宣称跨协议无损。详见 architecture.md 与 README。

## JSON 性能优化后的最新验收

- Debug / Release 的 `cargo test --offline --locked --all-targets`：均 76 个测试通过（核心 12、HTTP 20、JSON/借用/分配 21、协议 23）。
- 格式检查、严格 Clippy、构建全部二进制和示例通过。
- 独立进程 smoke：双 worker JSON/SSE、SSE/JSON 自定义插件、SIGTERM drain 通过。
- SIMD JSON 实测后端 NEON；已运行耗时和 allocation-counter 两类 release 微基准。
- scanner + 缓存改写、暖机 tape 读取、完整 SSE data 帧 + 复用容器：对应范围的零分配断言通过。
- 500 组生成 JSON、字节变异、所有 ASCII 控制字符/word-offset 检查、所有 SSE 分片点、重复/转义路由字段和共享输入不可变性验证通过。

详细样本、计量范围及尚未覆盖的 Linux SIMD/全网关负载验证见 performance.md。初始化阶段的 50 项记录为历史基线，不是当前测试总数。


## Windows 适配后的验收（2026-10-16）

本阶段修复监听选项/handle 继承、Windows console signals、平台可控退出、worker 失败后的完整回收、跨平台进程测试和 CI。没有修改 JSON/SSE 编解码热路径，也没有增加第三方依赖或本项目 unsafe 代码。

### 实际执行

- macOS arm64：Debug / Release `cargo test --offline --locked --all-targets` 均通过 **83** 个测试（核心 19、HTTP 20、JSON 21、协议 23）；Windows 多一项 console handler 注册测试，需由 Windows runner 执行。
- 格式检查、严格 Clippy、全部二进制/示例构建通过。
- Python unittest **11** 项通过：跨平台路径、Windows 进程组、Ctrl-Break 而非 terminate、临时控制台及其异常清理、非零退出码拒绝等。Windows 系统调用在 macOS 单元测试中被 mock，不是实际 OS 行为验收。
- 真实独立进程 smoke 通过：网关与插件各 24 次并发混合 JSON/SSE 请求；首个文本 token 后发 SIGTERM，剩余文本和 `[DONE]` 完整到达，退出码 0；清理自建进程。
- 安装的 `x86_64-pc-windows-msvc` target 对**实际 `src/core/src/runtime/platform.rs` 和其测试**完成类型检查。检查通过忽略目录 `target/windows-platform-check` 的小型 harness 引入原文件，仅依赖锁定版本的 Tokio/socket2 及 tracing；不含 HTTP/TLS，不代表全项目 Windows 构建成功。

### 仍未验证 / 工具链限制

- `cargo check --offline --locked --target x86_64-pc-windows-msvc --all-targets` 未完成：本机缺少 Windows C SDK/头文件，ring 构建在 `assert.h` 处停止。因此不能据此声称全项目 Windows 编译通过，也未生成/执行 Windows 网关二进制。
- 未在真实 Windows 执行 IOCP 多 reactor、console event 或活跃 SSE drain；这些回归已接入 Windows CI，但本次没有远端运行结果。
- Windows SCM dispatcher/安装管理、SO_EXCLUSIVEADDRUSE、关机强制期限下的长流保证仍不包含在本次实现；详见 windows.md。禁用 SO_REUSEADDR 不是独占绑定的同义词。


## JS 自定义协议 / fetch / on_billing 验收（2026-10-16）

### 实现范围

- 可选（默认启用）QuickJS JS 协议/过滤器宿主；标准 Rust 协议与现有同步 SDK 保持可用，增加异步 companion。
- JS 协议双向 JSON/SSE、受限异步 fetch、上游原始数据的 on_billing，累计用量快照与取消时的部分保留。
- 用户维护的 JS 私有格式和 Rust 私有 envelope 示例均未写入核心标准协议枚举。
- 新增 C/unsafe 依赖来自 QuickJS/rquickjs，本项目自身仍 forbid(unsafe_code)。这不同于上一阶段“未增加第三方依赖”的历史记录。

### 本机实际运行结果（macOS arm64）

- 默认 feature Debug / Release `cargo test --offline --locked --all-targets`：各 **113 项**通过（核心 25、HTTP/插件集成 42、JSON 21、协议 23、Rust 私有协议示例 2）。
- `cargo test --offline --locked --no-default-features --all-targets`：**93 项**通过（核心 23、HTTP 24、JSON 21、协议 23、Rust 私有协议示例 2）；包含不含 JS 的二进制明确拒绝脚本配置的测试。
- 默认/纯 Rust 严格 Clippy、fmt、构建二进制/示例；JS 示例 CLI `--check`。
- fetch 回归：POST/header/body、响应读取一次、网络 allowlist、禁重定向、体积/次数/超时、协议方法/计费钩子内 await、pending Promise/CPU/heap 限额、对象原型键与整数精度保护。
- 取消回归：挂起 JS Promise 的 VM/slot 释放，进行中 fetch 的本地 socket 在 Drop 后关闭；禁止后台 fire-and-forget。
- billing 回归：重复累计快照不相加、Anthropic cache 细分、转义 usage key、转换前提取、自定义金额、include_usage 关闭后保留上游快照、取消保留已观察数据且未知 output 不伪造为零；billing-only 原始 SSE 字节保持不变。
- 进程 smoke：标准双 worker、Rust filter、JS 私有协议+fetch+billing、Rust 私有协议四种场景通过；前三种各 24 次并发混合 JSON/SSE，再验证 SIGTERM 活跃流 drain；Rust 私有协议验证 JSON 和活跃 SSE drain。
- Python 平台分支单元测试仍 **11 项**通过。所有 HTTP 服务均为本地 fixture，未调用真实模型/产生模型计费。

### 不代表已经完成的验证

- 没有 Windows/Linux 真机或远端 CI 结果。本阶段 CI 已配置两种 feature 测试和四场景进程 smoke，但不能声称这些平台已经执行成功。
- 本历史阶段没有 JS 吞吐/尾延迟/长流 RSS 基准，隔离会话当时仍需重新编译源码；后续 JS 宿主优化的可信 bytecode cache 与微基准结果见本文末节，不代表完成了可变 context 池或全网关压测。
- fetch 是受限的缓冲 text/JSON 子集，不是完整浏览器 Fetch；没有任意动态 transport、热更新、JS 异步 on_finish、持久化账务结算或 exactly-once 外部扣款。

## njs 风格 JS 标准库验收（2026-10-16）

### 实现范围

- 内置白名单模块解析/加载器：buffer、crypto、fs、querystring、xml、zlib、process、util，支持默认/具名导入及 node: 别名；无任意 JS 文件、网络脚本、动态库或 OS 模块 loader。
- Buffer/编码、流式 TextDecoder、Rust 增量 SHA/HMAC、OS 安全随机、WebCrypto raw secret keys/HMAC/AES-GCM、有限 XML 只读树和有界压缩。
- fs 精确预打开普通文件能力，读写权限分离，异步 blocking pool；脚本级共享 I/O slot 在取消后持续覆盖尚未完成的 OS 任务；process.env 只含显式授权的安装时快照。
- UTF-8 字符串 hash.update 不创建中间 JS Buffer；byteLength 不先分配编码输出。TypedArray 输入借用；输出复制到 QuickJS 计量的 ArrayBuffer，防止外部分配绕过 heap 预算。
- 完整 API/参数/权限/性能限制见 javascript-standard-library.md；新增 standard_library.js / standard_library.toml 示例，CI 增加示例配置校验。

### 本机实际执行（Darwin arm64、rustc 1.95.0）

- `cargo test --offline --locked --all-targets`、`cargo test --offline --locked --release --all-targets`：各 **131 项通过**（核心 42、HTTP 43、JSON 21、协议 23、Rust 协议示例 2）。比上一阶段增加 18 项。
- `cargo test --offline --locked --no-default-features --all-targets`：**93 项通过**；标准库依赖仍由 javascript feature 管理，原生路径与旧 SDK 保持可用。
- 默认/纯 Rust 两种严格 Clippy、cargo fmt 检查、二进制/示例构建通过。
- src/core/examples/standard_library.toml 与 src/core/examples/javascript.toml 的 CLI `--check` 通过；不会执行真实模型请求或在初始化时开放 fs/fetch。
- Python unittest **11 项通过**；四种独立进程 smoke（内置双 worker、Rust filter、JS 私有协议+fetch+billing、Rust 私有协议）的并发 JSON/SSE 与 SIGTERM 活跃流 drain 通过。

新回归覆盖：Buffer 共享/复制/重叠 copy、数值读写和编码；UTF-8 跨片/BOM/fatal/孤立 UTF-16 代理项；SHA-256、RFC HMAC、AES-GCM 已知向量和篡改/usage/extractable 拒绝；querystring 原型键/重复键/畸形 UTF-8；压缩 roundtrip、每个截断点、校验和、trailing data、精确输出界限和解压膨胀拒绝；XML DTD/XXE/深度/只读拒绝；fs 越权、别名、只读、大小/次数、Unix 安装后 symlink 替换、取消后的共享 slot 与等待任务禁止写入；环境默认隔离及显式快照；默认拒绝 OS/任意路径模块；保留大量原生 Buffer 时触发 VM heap 限额；协议转换后的 JSON/SSE 与转换前 on_billing 使用标准库的实际 HTTP 链路。

### 未宣称完成

- 不等于完整 njs/Node.js/WHATWG 标准库兼容。XML C14N/签名/修改、非对称 WebCrypto、派生密钥、完整 fs/Stats/errno/同步 I/O、npm/require、timers 等不在本阶段实现范围。
- 没有 Linux/Windows 真机或远端 CI 结果；新增代码使用跨平台 Rust 库，三平台 CI 已覆盖默认/原生构建，但 macOS 成功不能代替这些平台验收。Unix symlink 回归不在 Windows 运行。
- 未测完整标准库吞吐、JS 长流 RSS、p99、硬实时或 Rust 1.88；现有 JSON 零分配断言仍通过，不代表新增 JS 模块零拷贝/零分配。
- 原生同步压缩/加密不能在函数内部被 JS interrupt 抢占；已开始的 OS 写操作不能撤销；权限模型不隔离恶意本机管理员，也不提供可靠账务事务/落盘保证。


## JS 热路径 / Rust 宿主 SDK 优化验收（2026-10-16）

### 完成范围

直接 bounded Serde↔QuickJS bridge、VM-local 增量计量 JSON state/append、惰性标准库、有界可信 bytecode cache、isolated/inline 执行模式、有界排队/在途任务及取消、已完成会话显式释放、fetch 直接桥接、raw 协议输入、批量事件/delta、context 投影与 SSE 计费订阅。Rust 宿主 JSON 支持局部提取/原文保持/替换/包裹/直接 simd-json 序列化，标准三协议 JSON/SSE 操作复用已有实现；私有协议仍归用户维护。

### 实际通过（Darwin arm64、Rust 1.95.0）

- 默认 Debug 和 Release：`cargo test --offline --locked --all-targets` / `--release --all-targets` 各 **147 项通过**（核心 54、HTTP 46、JSON 22、协议 23、Rust 协议示例 2），示例目标参与编译。
- 纯 Rust：`cargo test --offline --locked --no-default-features --all-targets` **94 项通过**（核心 23、HTTP 24、JSON 22、协议 23、Rust 示例 2）。原生 scanner/tape/SSE 的零分配断言保持通过。
- 默认/纯 Rust 严格 Clippy `--all-targets -- -D warnings`，cargo fmt 检查、全部二进制/示例构建通过。
- host_protocol.toml / standard_library.toml / javascript.toml 的 CLI `--check` 全部通过，CI 增加宿主协议示例校验。
- Python unittest **11 项通过**；四种独立进程 smoke（标准双 worker、Rust filter、JS 私有协议+fetch+billing、Rust 私有协议）均通过并发 JSON/SSE 或其对应请求场景、活跃 SSE drain 与 SIGTERM 退出。
- 已实际运行 isolated/inline 两种 Release JS 微基准；结果、采样和线程分配计量限制见 performance.md。旧 baseline 原始文件未覆盖。

新增回归：JSON pointer 选择的 200 组差分、完整未知子树校验、转义重复前缀/精度/raw 文本；宿主三协议请求响应与 stateful SSE/关闭/EOF、getter 再入不死锁；state 深层修改、数组/删除/外部 alias 快照、失败写入、追加限额、getter 再入合并结果预算；直接桥接 toJSON/undefined/function/symbol/Buffer/Date 与数组长度快照；cache 不泄漏模块/闭包状态；isolated CPU 不饿死网络 timer；raw 模式 SDK 入口一致；HTTP 私有 raw 协议 + 原生 codec、batch/context/计费订阅与 request-only max_instances=1 的立即释放。

完整回归中曾暴露“安装校验/请求专用 VM 的异步 Drop 暂占实例额度”问题，已改为完成路径等待 executor 销毁确认，取消/普通 Drop 仍有界且不阻塞等待。修复后 Debug/Release 均通过，不靠重试掩盖实例额度竞态。

### 保留边界

- 没有 Linux/Windows 真机或远端 CI 结果，没有 Rust 1.88 执行记录；跨平台 CI 已配置，不能将 macOS 验收冒充这些结果。
- 微基准不等于整网关 RPS/p99/TTFT/长流 RSS；默认 isolated 的极短热钩子因调度可能更慢，见对照表。
- bytecode 仅来自同进程同版本编译产物，128 项/16 MiB 有意进程寿命保留；没有加载外部 bytecode、可变 VM 池或热更新。
- native codec/scratch/cache 不在 QuickJS heap 内；原生同步函数不可在函数内被 QuickJS interrupt 抢占。默认隔离只保护网络 reactor，不承诺硬实时或对恶意租户的完整 OS 沙箱。
- state 是受限 JSON 树并采用外部赋值快照语义；模块局部变量保存 codec/Buffer/CryptoKey 等资源。不是把所有 JS 对象透明 Proxy 化，不宣称完整 Node/njs 兼容或无损厂商协议全集。


## NGINX 风格输出链 / 内存生命周期 / JS 过载清理验收（2026-10-16）

### 实现范围

- BufferChain 支持 Buf / chunks_vectored、O(1) 剩余字节计量、跨片消费和已消费底层存储释放。完整 SSE 事件保持单个 HTTP frame/chunk，不拼接 payload，不等待后续 token。
- 普通 JSON 精确 Content-Length；转换/response filter 输入 slab 在发送输出前归还。输出数据持有 lifecycle/原始直通 slab，完整消费与部分取消的状态及 admission 释放独立于 EOF poll。
- PreparedRoute 预解析固定 URL，并缓存 Gemini 的 stream/non-stream 地址。
- isolated JS 在 VM 创建前预留独立 cleanup 容量，VM 所有权与 reservation 一起跨任务/oneshot 移动，避免普通队列满或就绪结果取消时在网络 reactor 销毁 VM。close 等待实际清理，清理析构 panic 不终止 executor。默认每线程 256 个 cleanup reservations，覆盖创建中/活跃 VM 与待清理 VM；普通工作仍最多 128 排队 + 128 在途。
- 新增 scripts/perf_gateway.py 与 6 项纯解析/fixture 单元测试，支持指定保留的旧二进制进行 old/new 交错对照。无外部依赖、无真实 API 调用。

### 本机实际通过（Darwin arm64）

- 默认 Debug / Release 全目标 Rust 测试各 **166 项通过**：核心 69、HTTP 49、JSON 22、协议 23、公开 SDK 1、Rust 私有协议示例 2；示例目标均参与编译。明确计入公开 SDK 测试，避免与历史小节漏计此项混淆。
- 纯 Rust `--no-default-features --all-targets` **107 项通过**：核心 32、HTTP 27、JSON 22、协议 23、公开 SDK 1、Rust 示例 2。
- 默认/纯 Rust 严格 Clippy `--all-targets -- -D warnings`，cargo fmt 检查，Debug / Release 二进制和示例构建通过。
- Python unittest **19 项通过**；四场景独立进程 smoke 均通过并发 JSON/SSE、转换/插件、活跃 SSE drain 与 SIGTERM 退出。
- 默认配置、host_protocol.toml 的 release CLI `--check` 通过；原生 scanner + cached splice / warmed tape 分配基准仍各 0，融合转换复用输出仍 3 allocations / 217 allocated bytes。
- 修改前独立保留的 release 与优化版完成本地 wire 对照：5 个转换 SSE 事件从 20 个 HTTP chunks 减至 5 个；720-byte payload 的 HTTP body 线级长度从 829 降至 754 bytes。普通 JSON 257-byte payload 从 269-byte chunked body 改为准确 Content-Length 的 257-byte body。
- 可复现 benchmark 完整运行与 64-token 短运行通过；合成 burst 样本、命令及测量限制见 performance.md。原始路径 payload 保真，不按短样本宣称生产吞吐提升。

本轮新增 **18 项 Rust 回归**：缓冲链 4、固定长度响应完成/取消 3、slab 持有/归还 2、JS 满载/就绪结果/清理预留 5、清理 panic 隔离 1、实际 HTTP wire framing 3；另强化原有 Bytes-based Body SDK 构造测试。

### 未包含 / 未宣称完成

没有新依赖或本项目 unsafe；未实现 SO_REUSEPORT/affinity、分层 admission、全局字节预算、非阻塞日志或 typed 全协议输出。没有 Linux/Windows 真机、远端 CI、真实模型/TLS 压测、长期 RSS/慢读者 soak 或生产 p99/吞吐结论。HTTP data 消费完成不表示客户端应用已收到或 TCP 已 ACK；executor 崩溃、不可抢占宿主代码永久阻塞和进程强退不受硬实时清理承诺覆盖。


## 显式配置重载与默认路径验收（2026-10-16）

### 完成范围

- CLI 统一默认当前目录 `restai.toml`，支持 `-s reload` / `--signal reload`，保留 `-c` 自定义路径；`-t` 不要求密钥、不创建控制文件，与 reload 互斥。
- 文件驱动入口 `runtime::run_config`；旁路带 256-bit OS 随机令牌的 loopback 控制通道，串行、消息有界、请求读写有超时，命令等待实际确认。控制文件 create_new 排他创建，Unix 0600，正常退出按所有权清理；不自动抢占崩溃残留。
- 新 TOML/密钥/JS/所有 worker Gateway 完整准备后，一次性切换请求快照。已有 keep-alive 的下一请求使用新配置；已开始的普通请求/SSE 保留旧快照；新旧代际共用连接/在途请求信号量。
- 新增直接依赖 `getrandom 0.3.4` 用于控制令牌，复用锁文件中已有版本；未新增本项目 unsafe。SDK 旧入口保持非文件驱动行为。

### 本机实际通过（Darwin arm64、Rust 1.95.0）

- `cargo fmt --all -- --check`。
- `cargo test --offline --locked --all-targets`：**180 项**通过（核心 73、CLI 3、HTTP 49、JSON 22、协议 23、公开 SDK 1、重载进程 7、Rust 示例 2）。
- `cargo test --offline --locked --no-default-features --all-targets`：**120 项**通过（核心 36、CLI 3、HTTP 27、JSON 22、协议 23、公开 SDK 1、重载进程 6、Rust 示例 2）。
- 默认与纯 Rust 的严格 Clippy：`--all-targets -- -D warnings`。
- Debug 全部二进制/示例与 release 主二进制构建；release `--help`、默认 `-t`；Debug 默认 `-t`、host_protocol.toml / standard_library.toml 校验。
- Python unittest **19 项**通过；四种独立进程 smoke 的混合 JSON/SSE、插件/协议与 SIGTERM 活跃 SSE drain 全部通过。
- release 独立进程：默认路径启动、重载确认、无效 TOML 拒绝、修复后再重载、PID 不变、SIGTERM 正常退出及控制文件清理。

新增 **14 项 Rust 回归**：控制文件权限/排他/清理、控制认证及错误恢复、消息长度/终止符、配置暂时移除时身份保持（4）；CLI 默认/参数顺序/冲突（3）；真实二进制默认重载+keep-alive+旧 SSE+跨代际 admission、服务端密钥环境、JS 更新及错误回滚、自定义绝对路径跨目录重载、默认无密钥校验、缺失实例失败、路由/上游/请求限额更新（7）。纯 Rust 不执行 JS 更新回归。回滚场景另覆盖重复操作后的错误语法、缺失密钥、未知协议、静态参数变更和配置文件暂时缺失。

### 保留边界

- `listen`、`workers`、`max_connections`、`max_inflight` 的变更拒绝整个 reload，需重启；请求头/下游写超时只作用于新连接。没有监听 socket/worker 代际热切换、SIGHUP 或自动文件监视。
- 控制目录必须可信、可写。Windows 继承父目录 ACL；强杀/掉电残留需人工确认原实例退出后清理。控制确认超时或连接中断不能当作回滚成功，应检查服务日志。
- 旧请求持有的 JS 权限不因 reload 立即撤销；JS/缓冲/连接池按代际保留，旧长流跨越多次重载可能使资源叠加。不提供长期 RSS、吞吐或尾延迟结论。
- 未执行 Linux/Windows 真机、远端 CI、Rust 1.88 或真实模型请求；现有跨平台 CI 会运行新增集成测试。此次只构建与检查 release 主二进制，未重新运行全部 release Rust 测试。


## 上游请求性能修复验收（2026-10-16）

### 实现与边界

- CLI 日志独立安全复制的 stdout 句柄，有界 lossy 队列，阻塞输出不会持有网络线程或进程退出时的全局 stdout 锁；容量满丢弃并累计计数，恢复后报告。正常退出刷新尝试上限 100 ms。
- 跨 worker/代际共享读体、执行、路由与 origin 配额、编码 body payload 预算。慢上传不预占执行名额；取消/失败/输出消费按 RAII 释放。既有全局预算和新 `max_reading` / `max_buffered_body_bytes` 修改需重启。
- 内置无 JSON hook 大包转换受限 offload；同协议无 response/billing hook 且已知合法 Content-Length 的普通响应 pull-based 直接转发，最终 frame 保留生命周期。其他需观察/转换或未知长度响应仍有界缓冲。已发出的 200 无法在随后截断/超时时改写，使用传输错误关闭。
- HTTP/1 错误/转换终止后的尾部异步有界 drain；不延迟客户端结束、不重试，不承诺尾部尚未读完时可立即复用连接。取消/流错误不启动 drain；HTTP/2 不额外 drain。
- reload 按 worker 复用兼容 Client/缓冲池，而不是所有 worker 复用第一个 worker 的连接池。连接超时改变时新建 Client；路由、模型和密钥按新快照生效。

### 本机实际通过（Darwin arm64、Rust 1.95.0）

- `cargo fmt --all -- --check`。
- 默认/`--no-default-features` 两套 `cargo clippy --offline --locked --all-targets -- -D warnings`。
- `cargo test --offline --locked --all-targets -- --test-threads=1`：**199 项**（核心 77、CLI/日志 4、HTTP 61、JSON 22、协议 23、公开 SDK 1、重载进程 9、Rust 示例 2）。
- `cargo test --offline --locked --no-default-features --all-targets -- --test-threads=1`：**139 项**（核心 40、CLI/日志 4、HTTP 39、JSON 22、协议 23、公开 SDK 1、重载进程 8、Rust 示例 2）。
- Python unittest **19 项**；四组真实进程 smoke 的并发 JSON/SSE、JS fetch/计费、Rust 插件/私有协议和 SIGTERM drain 全部通过。
- 配置 `--check`、Debug 二进制/示例构建通过。新增 stdout pipe 无读者的进程测试完成 2000 请求，并在 Unix 验证 SIGINT 正常退出；日志饱和及退出时长有单元/进程回归，单条日志另有 16 KiB 截断上限。
- 共享 `target/release` 被另一个源码快照写入过，最初所谓前后对照的二进制 SHA-256 相同，**该对照作废**，已写 INVALID 标记，不用于加速或无回退结论。随后使用独立 `target/upstream-performance-final` 离线重建所有 release 依赖并核对 depfile 指向当前工作区。
- 该独立 release 的 wire 验证通过；每请求 20000 文本片段，6 次计量/2 轮，本机墙钟中位数原始 SSE 为 3.821 / 3.157 ms，转换 SSE 为 31.184 / 30.377 ms。只是新版本合成样本，没有可信旧版本对照，不据此宣称性能提升。

本轮未新增依赖或本项目 unsafe。没有真实 TLS/H2、Linux/Windows 真机、长期 RSS/soak 或生产 p99 验证；body 预算不是总 RSS 硬上限。新增大包 offload 不覆盖原始 scanner、SSE 转换或可信同步 Rust hook。较早的并行重载测试曾命中临时端口占用；完整验收串行执行，避免该端口竞争。


## 独立协议模块重构（2026-10-16）

### 架构变更

- OpenAI、Anthropic、Gemini 独立为 `codec/protocol/<name>/{mod,request,response,stream,billing}.rs`，每个模块通过独立 `protocol-*` Cargo feature 控制。默认仍为全部三协议 + JavaScript。
- `Registry::default()` 可显式只注册一个具体 `Adapter`；`Registry::builtins()` 只装配编译启用项。保留 `BuiltinAdapter`、`WireProtocol` 与原 SDK 路径；未编译协议明确报错，禁用 facade 的流 codec 不 panic、不静默成功。
- 配置/网关不再包含供应商专属路由、鉴权或错误 envelope 分支，初始化时通过适配器准备 URL、路由元数据和固定请求头。每协议 SSE 实现不再保留运行时协议 enum；SIMD 借用和融合输出路径保留。用量提取随所属协议裁剪。
- 不包含动态 `.so`/WASM 装载或新的生产依赖。`--no-default-features` 现在是零内置协议核心；前文历史记录中“三协议无 JS”的命令，在本版本需使用 `--no-default-features --features protocols`。

### 实际完成的检查

- `cargo fmt --all -- --check`。
- 默认 `cargo clippy --offline --locked --all-targets -- -D warnings`。
- 默认 `cargo test --offline --locked --all-targets`：**210 项通过**（库 78、CLI/日志 4、HTTP 61、JSON 22、独立模块 10、协议 23、公开 SDK 1、重载进程 9、Rust 私有协议示例 2）。
- `cargo test --offline --locked --release --test json --test protocols --test modules`：**55 项通过**（22 + 23 + 10）。
- `--no-default-features` 下逐组执行 `clippy --all-targets -- -D warnings` 和 `test --all-targets`：空 features、三个单协议、三种双协议、`protocols`、仅 `javascript`、`javascript` 分别配三个单协议，共 **12 组**；均通过。纯核心保留自定义 Rust 适配器、JSON/SSE 基础设施和公开 SDK 测试。
- 新增 JS 宿主可用性测试在默认、仅 JavaScript、JS 分别配三个单协议中通过，验证 createDecoder/createEncoder 对可用模块成功、禁用模块报错。
- 新增融合 SSE 分配预算测试在默认 Debug/Release、无 JS 的 OpenAI+Anthropic、无 JS 三协议组合中通过：最多 3 次分配/事件，最多 256 B/事件的平台容量预算（本机实测仍 217 B）。已启用协议的单模块真实 HTTP 测试验证普通 JSON/SSE 字节保真、固定版本头与 Gemini 两种预编译 URL。
- 默认 Debug/Release 二进制及示例构建成功；默认配置、host_protocol.toml、standard_library.toml 的 CLI `--check` 成功。
- Python unittest：**19 项通过**。
- 独立进程 smoke：内置双 worker、Rust filter、JS 私有协议 + async fetch + billing、Rust 私有协议四类均通过；包含并发 JSON/SSE、活跃 SSE drain 与 SIGTERM 退出。
- CI 新增单/双/三协议与 JS 功能组合矩阵，并将 Release JSON/协议/独立模块测试纳入三平台检查。CI 配置已更新，不代表远端或 Linux/Windows 真机已经运行。

### 性能证据及限制

改动前先重新构建并独立保存 Release 二进制，而不是拿过期产物或相同新二进制伪装 baseline。随后同机旧/新交错测量：融合复用输出 381.35 → 374.50 ns/token，20,000-token 本地 HTTP 转换 29.554 → 28.992 ms，原始 SSE 转发 3.1835 → 3.213 ms（约 +0.9%，各轮样本区间重叠）。scanner/splice 与暖机 tape 各 0 分配，融合复用输出仍 3 次 / 217 B；固定小响应 wire framing 保持一致。

完整方法、CPU/分配/耗时表和复现命令见 performance.md“独立协议模块重构验收”。原始结果保存在本机忽略目录 `target/modular-baseline/`。没有将小幅改善/波动表述为所有机器/所有负载的严格不退化保证；未做真实外部模型、TLS/H2、高并发 p99、Linux/Windows 实机性能或长流 RSS soak。本次只对已测路径未见实质性退化负责。


## 共享内核与三入口重构验收（2026-10-17）

- `src/kernel` 是唯一 codec/usage/pricing/Session 实现；CLI 与网关 embed 的执行统一至 `src/gateway_runtime`。旧 codec 快照、同步脚本、embed engine/billing 副本已删除。
- `scripts/check_shared.sh` 成功运行：workspace 全功能/全目标 **261 项 Rust 测试**，无默认 feature、单协议及跨入口 feature 合并组合，严格 Clippy、release JSON/协议测试、rustdoc。
- 三入口类型一致性及 localhost CLI/embed/client 内容与 usage 一致性通过；宿主时钟和确定性客户端时间也分别断言。
- WASM debug baseline、release baseline、release simd128 构件均实际运行 **19 项** JS 测试；包含 browser-target glue 初始化，但不是实际浏览器兼容性验收。
- Swift/macOS smoke 通过；Go 使用 `-race -count=1` 强制实际执行，避免 cgo 外部动态库变化被 Go 测试缓存掩盖。
- iOS/Windows 检查范围仍仅为 kernel/client/FFI 的 Rust target cargo check；不是完整原生网关跨平台构建。
- Python 19 项测试与独立进程 smoke 通过，含双 worker、混合 JSON/SSE、Rust/JS 插件、自定义协议、billing、活跃 SSE 下 SIGTERM drain。
- release 分配次数及 allocated bytes/op 与重构前一致；SSE 7 轮交错微基准中位差异约 1%，见 shared-kernel.md。没有把此结果宣称为整体 HTTP RPS 提升。
- 没有调用真实付费 LLM；Android/.NET 工具链、真实浏览器与移动设备仍未验证。


## 模型路由、可观测性与统一计量验收（2026-10-17）

实现契约见 [gateway-v2.md](gateway-v2.md)，包含开关成本、回退样本和复测的真实性能报告见 [gateway-v2-performance.md](gateway-v2-performance.md)。以下是本轮独立 `target/gateway-v2-verified` 的实际结果，不将历史版本测试数、旧 target 缓存或远端 CI 定义当作当前验收。

### 实际通过

- workspace 全 features/全 targets：**364 项 Rust 测试通过、0 失败、4 项显式 ignored**。3 项手工 release 组件基准随后显式执行；另一项为父恢复测试调用的子进程 helper，不单独启动。
- workspace 无默认 features/全 targets：**140 项通过、0 失败、3 项显式 ignored**。最初纯核心严格 Clippy 暴露了测试辅助函数 cfg 过宽，已与 OpenAI 测试模块条件对齐；修复后全 workspace 纯核心测试与 Clippy 均重跑成功，不以 allow(warnings) 掩盖。
- workspace 全功能和纯核心严格 Clippy；OpenAI-only、Anthropic-only、Gemini-only、JavaScript-only 的 core/embed/runtime 严格 Clippy；`cargo fmt --all -- --check`。
- kernel release：**52 项通过**，包括 JSON 22、metering 7、protocols 23。借用文本/函数工具证明、融合 model/stream/usage 改写、原始字节保持与暖机零分配断言在本轮成功运行；CI/shared 检查已纳入 metering release 测试。
- kernel/client 的 WASM 全功能和 `--no-default-features --features wasm` 两组 cargo check；共享实现/依赖边界检查通过。没有将 cargo check 表述为本轮重新运行全部浏览器/移动端绑定测试。
- **47 项 Python 单元测试**通过；Go mock/loadgen 的 fixture 测试通过；共享检查脚本 shell 语法通过。新增配置回归保证 before/default 保持相同入口，features/observed 只启用预期路由、指标、trace 和 usage 开关。
- Debug/Release 二进制/示例构建；新组合 `src/core/examples/gateway.toml --check` 无需真实凭据、不创建 report/journal 文件。
- 四类原有 CLI smoke（普通 runtime、Rust filter、JS 私有协议、Rust 私有协议）、新增路由/metrics 独立认证/readiness/W3C/report flush smoke、access 的密钥 reload/精确资金记录/正常停机 smoke 均通过。均为 loopback 合成 fixture，没有付费模型调用。
- 测试 cfg 修复后的 release SHA-256 与正式 A/B 实测文件完全相同：`8d8c8393aff79399bb7d75d627e4554b3fa89e3903847bfc05ed0a41a15f28d3`。
- 小 JSON/SSE：120 条正式 A/B、60 次完整语义校验；20,000 事件 SSE：30 条/30 次；独立长 SSE 转换复测：15 条/15 次。全部 0 错误，mock 计数验证每请求只调用一次上游且流模式不变。短测原始回退数据与复测一起保存，不挑最好的一轮。

### 证据和重跑入口

`docs/benchmarks/gateway-v2-validation-2026-10-17.json` 记录命令、返回码和测试计数；同名 `.tar.gz` 保存实际日志，包括已修复的纯核心 Clippy 初次失败及其成功重跑，明确区别失败与最终结果。源码快照、原始基准、线级 capture、统计、哈希与完整复现命令见性能报告。

推荐隔离 target，避免历史 feature 组合/旧源码产物混用：

```sh
cargo fmt --all -- --check
cargo clippy --offline --locked --workspace --all-features --all-targets \
  --target-dir target/gateway-v2-verified -- -D warnings
cargo test --offline --locked --workspace --all-features --all-targets \
  --target-dir target/gateway-v2-verified -- --test-threads=1
cargo test --offline --locked --workspace --no-default-features --all-targets \
  --target-dir target/gateway-v2-verified -- --test-threads=1
cargo test --offline --locked --release -p restai-kernel \
  --test json --test metering --test protocols --target-dir target/gateway-v2-verified
python3 -B -m unittest discover -s scripts -p 'test_*.py'
python3 -B scripts/check_shared_boundaries.py
```

### 没有冒充完成的范围

没有本轮新功能组合的真实 TLS/H2/Linux/Windows 性能、远端 CI、MSRV 1.88、长时间 RSS soak、开放流量或最大配置规模性能认证；组件纳秒基准不是 HTTP latency，20,000 事件 burst 不是长时间稳定性测试。供应商账户 quota/账务仍为本节点，fallback 只在发送前或后续请求，不重放已发出的推理；JSONL 观测不是 durable 财务 journal。本轮仅新增 `httpdate = "=1.0.3"` 为直接依赖，锁定解析集合未新增/删除任何 package/version；实际依赖差异见 provenance。


## gateway_runtime / kernel 职责化目录整理（2026-10-17）

结构、职责和迁移表见 [source-layout.md](source-layout.md)。这次只整理实现 owner、拆分模块、更新内部引用与测试路径，没有更改协议/准入/账务算法、Cargo dependencies/features 或服务配置。原 SDK import 由静态 re-export 保持；原用户 `config.rs.orig` 备份未修改。

### 本轮实际验收

- 独立 target：`target/source-layout-verified`，不覆盖前一轮性能验收构件。
- workspace 全功能/全目标：**367 项 Rust 测试通过，0 失败，4 项显式 ignored**。相比此前新增 kernel 公开 API 1 项、runtime 公开 API/可选 Tower 2 项。
- workspace 无默认功能/全目标：**142 项通过，0 失败，3 项显式 ignored**。不启用 Tower，少一项对应的 API 测试。
- 上述 ignored 包括 3 项（纯核心 2 项）手工 latency 微基准，本次目录整理未重新执行；另 1 项是已由父恢复测试启动并验证的 crash helper，不能简单解释为漏测资金恢复。
- kernel release JSON/metering/protocols/public_api：**53 项通过，0 失败**。
- 严格 workspace Clippy（全功能/纯核心）、OpenAI-only/Anthropic-only/Gemini-only/三协议无 JS/JavaScript-only 检查均成功；fmt、严格 rustdoc、WASM 全功能与纯核心 cargo check 均成功。
- **52 项 Python 测试通过**（新增目录 owner 检查的 5 项），共享依赖/唯一实现边界检查通过。
- Debug 全部二进制/示例构建，四类 CLI smoke、路由/独立 metrics/readiness/trace/report smoke、access/key reload/资金 journal smoke、新组合配置 `--check` 均成功。全部为 loopback 合成 fixture，没有真实模型请求。
- Release 分配检查仍为 scanner/splice **0 次 / 0 B**，暖机 tape **0 次 / 0 B**，融合复用输出 **3 次 / 217 B**；不宣称全 HTTP 请求零分配。
- 对迁移前快照逐字节校验：**39 个** codec/供应商协议/usage/price/clock/JS 静态资源及备份文件保持一致；两 crate manifests 保持一致。其余重构涉及文件拆分、静态导入/re-export 与测试路径调整，不通过引入包装层“复用”旧实现。
- 资金 crash recovery 子测试采用当前 `module_path!()` 定位；TLS fixture 基于 crate manifest 根定位。避免模块层级改变导致只编译不执行子测试或找不到 fixture。
- 前一轮 gateway-v2 的 **10 个历史证据文件校验和全部通过**；没有改写原始基准、源码归档或来源清单。

实际命令、返回码、source audit：`docs/benchmarks/source-layout-validation-2026-10-17.json`；日志归档为同名 `.tar.gz`。完整本机日志和迁移前源码分别留在 `target/source-layout-validation/`、`target/source-layout-before/`。

本轮没有新增 HTTP RPS/p99、真实 TLS/H2、Linux/Windows 实机或长期 RSS soak 的性能结论；不能把历史 before/after 二进制测量移作本次重构构件的认证。此次采用功能、跨入口类型、公开 API、feature/WASM 依赖边界和分配不变量验证。

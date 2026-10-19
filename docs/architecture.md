# 架构与 NGINX 对标

## 源码组织

项目现在是“一份共享内核，三种运行入口”；crate 之间有实际编译边界，不再保存 portable 源码快照或两套网关 engine。
完整依赖、WASM、性能和兼容性说明见 [shared-kernel.md](shared-kernel.md)。

```text
src/
├── kernel/                     # 唯一可移植纯计算内核
│   └── src/
│       ├── codec/              # buffer / JSON / SSE / event batch
│       ├── protocol/           # SDK 契约、canonical 类型、内置协议与计量证明
│       ├── billing/            # usage / pricing / host-owned display ledger
│       ├── client/             # client config / snapshots / Session
│       └── support/            # errors / host-injected clock
├── gateway_runtime/            # CLI 与 embed 唯一原生执行层
│   └── src/
│       ├── config/             # legacy Config、宿主策略与凭据
│       ├── gateway/            # engine / body / state
│       ├── governance/         # access / routing
│       ├── extensions/         # native plugin / javascript
│       ├── observability/      # config / trace / reports / metrics / exporter
│       └── integrations/       # control / native / tower / tasks
├── core/                       # 独立服务与旧 restai::* 门面
│   ├── src/main.rs             # CLI
│   ├── src/gateway/            # listener / Hyper / 写超时，委托共享 engine
│   └── src/runtime/            # workers / signals / 文件 reload 控制
├── embed/                      # 宿主网关门面、Axum 挂载
└── client_embed/               # 客户端门面、WASM / JS / 原生 FFI 绑定
```

两库的 `lib.rs` 只进行静态模块装配和 API re-export；旧 SDK 路径不要求调用方跟随文件迁移。
目录规则、文件归属与防重复检查见 [source-layout.md](source-layout.md)。

`restai::buffer/json/protocol/sse/billing/Error` 与 embed/client 的相应类型来自同一个 kernel；
`restai::plugin/javascript/config/state` 与网关 embed 来自同一个 native runtime。
默认 workspace 成员入口仍为 core，完整内核与三入口测试使用 `cargo test --workspace --all-features`。
原 SDK 主路径继续导出；底层默认时间戳和 HTTP 错误转换的迁移注意事项见 shared-kernel.md。

## 协议模块的静态装配

借鉴 NGINX 的模块装配/初始化思路，而不引入 Rust 动态库 ABI：编译时选模块，配置阶段注册与校验，每请求创建有界的私有 codec 状态。协议模块与原有 `Module`/`Filter` 请求过滤器职责不同：前者实现 wire 协议和 transport policy，后者提供有序生命周期钩子。

- `protocol-openai` / `protocol-anthropic` / `protocol-gemini` 独立启用；`protocols` 是三者合集；CLI 默认再加 `javascript`，kernel 默认三协议，embed 默认空 feature。禁用的目录不参与编译。
- `Registry::default()` 是空装配表，`register_adapter(Arc::new(protocol::openai::Adapter))` 可只注册一个已编译模块；`Registry::builtins()` 仅安装已启用项。配置与重载引用未安装/未编译模块均失败，不影响正在服务的旧快照。
- 各协议目录负责请求/响应/SSE、用量提取、finish reason、URL/鉴权头/错误 envelope；公用 canonical 类型始终存在，纯核心仍可注册第三方协议。原始注册 API 和 enum facade 保持源代码兼容。
- `validate_client_path`、`path_metadata`、`upstream_urls`、`upstream_headers` 在路由准备阶段执行，结果保存在 `PreparedRoute`；`error_body` 只在错误响应调用。默认 transport policy 保留第三方适配器的固定 POST JSON + Bearer 行为。
- SSE decoder/encoder 在创建时就确定具体协议，不再存储运行时协议 enum 或逐 token 匹配三套实现；共用 `Output` 将借用文本/工具参数直接传给目标 encoder，不经过额外 owned Delta。保留现有 trait 调用次数，正常 token 路径没有新增动态装载、HashMap 查询、锁或异步调度。
- 原生网关不动态加载协议 `.so`/WASM 插件或在线安装协议；客户端 WASM 是单独构建的入口。改变编译模块集合需要重建/重启；已安装模块内的路由/JS 配置仍走原有原子快照重载。

`tests/modules.rs` 在零/单/多协议及 JS 组合中执行，验证独立注册、请求/响应/SSE、融合转换、禁用协议错误和纯核心自定义适配器。三协议完整矩阵与真实 HTTP/重载集成测试仅在三协议均启用时执行，避免将缺少模块误当作协议错误；无 JS 全协议回归用 `--no-default-features --features protocols`。

## 1. 事件循环与阶段推进

```text
main/control runtime ── local reload IPC / Unix signals / Windows console events / host future
                    └── CancellationToken
    ├── worker-0 / current-thread runtime / reactor
    ├── worker-1 / current-thread runtime / reactor
    └── ...
          shared nonblocking listener clones
          HTTP/1.1 downstream connections
              ↓ global connection semaphore
          Accepted → Reading → Routing → Connecting → Headers
              ↓ global inflight semaphore retained for entire body
          Streaming → Completed / Failed / Cancelled
```

NGINX 的就绪事件/定时器在本项目中由 Tokio/Mio reactor 和 Future 的 poll/waker 状态机承担，而不是重复实现 HTTP/TLS 和 epoll 边缘触发细节。Linux 使用 epoll，macOS/BSD 使用 kqueue，Windows 由 Mio 通过 IOCP 适配就绪接口。`RequestState` 在此之上暴露可观察、检查合法转移的业务阶段；不能把 enum 名称本身当成完整 I/O 状态机。

每个 worker 独立上游 Client/连接池和缓冲池；连接/读体/执行 admission、编码 body 字节预算与路由/origin 计数全局共享，所以增加 workers 不会悄悄扩大配置的并发上限。当前共享监听 socket，没有实现 NGINX accept mutex 或 SO_REUSEPORT worker 分流，也没有 CPU affinity。线程错误会通知控制 runtime，统一取消退出。监听 socket 在注册前克隆，各自只由所属 reactor 操作；Windows 禁用 SO_REUSEADDR 并关闭监听 handle 继承，Unix 保留快速重绑定策略。跨 reactor 的实际 accept、就绪恢复及一个 clone 退出后的其余 clone 工作由回归测试覆盖；不能把平台抽象存在当成 Windows 实测结果。

连接数超限直接关闭新连接，请求数超限返回 503；不建立隐式无界等待队列。Hyper 管理 HTTP framing 和 keep-alive。当前下游仅 HTTP/1.1，上游 HTTPS 可用 rustls/HTTP2。

## 2. 请求与内存所有权

NGINX pool 的“请求结束统一释放”在 Rust 中映射为生命周期持有对象和 RAII，而非重新写一个 unsafe C arena：

- `Lifecycle` 持有请求上下文、每请求插件状态、执行/路由/origin permit 和普通响应的编码 body 字节预算；响应 body 持有它直到完成/断开。
- `BufferPool` 只缓存不超过 `buffer_size * 2` 的 `BytesMut`，缓存个数受 `cached_buffers` 约束。
- `BufferLease` 读入有界请求/普通响应。已知合法 Content-Length、同协议且无 response/billing hook 的响应直接流式共享 Bytes，最终 data frame 持有 lifecycle；其他需要缓冲的同协议原始响应 freeze 为 `PooledBytes`；完成转换/JSON filter 且输出不再借用输入时，在发送之前释放原始 lease。只有 `Bytes::try_into_mut` 成功才回收共享输入，保证 HTTP body 不被覆盖。普通 JSON 设置准确 Content-Length；生命周期随输出数据持有，未消费/部分消费取消为 Cancelled，全部交给 transport 后为 Completed，不依赖 Hyper 再次 poll EOF。
- SSE 不 collect 整个流。Decoder 只保留未完成事件；变换按 `buffer_size` 分批；工具状态大小与数量受限。
- 转发链路没有生产/消费任务间无界 channel。下游不 poll body 时，应用不继续拉取上游；内核 socket、Hyper/reqwest 仍有各自有界内部缓冲，不能把应用无队列等同于系统零缓冲。
- 原生插件是可信代码，其内部自行申请的内存和阻塞操作不受网关隔离。输出 expansion 检查不能阻止插件在返回前先分配大量内存。

粗略的应用内存组成是每 worker 缓冲缓存 + 活跃连接内部 I/O 缓冲 + 在途请求 JSON/转换状态。JSON Value、序列化目标、输出事件可能同时存在，不能用 `max_request_bytes` 直接宣称单请求 RSS 上限；应结合压测测量放大系数。

## 3. Buffer chain 与零拷贝边界

`Bytes` 是共享底层存储的只读 buffer；`BufferChain` 对应 NGINX chain 的职责，并实现 `bytes::Buf` / `chunks_vectored`。`Event::encode` 的 `data:`、payload slices、换行组成同一条链；单事件/单个大事件仍直接共享该链。转换或 SSE filter 的当前已就绪批次通过 `Event::encode_into` 合并小事件，以至多 64 KiB 的连续 HTTP data frame 交给 Hyper；不会拆开一个 SSE 事件，超过合批阈值的单事件单独共享输出，仍受既有事件大小限制。合并只消费当前解析片段产生的事件，既不等待未来 token，也不增加定时器或预读队列。批次内每个 SSE 事件的字节序列保持不变，HTTP chunk 不再与事件一一对应。原始同协议透传不进入合批。Hyper 负责最终 socket/vectored writes；一个 HTTP chunk 不等于一个 TCP 包或一次 syscall。公开 `gateway::Body` 默认仍是 `Bytes` 数据类型，内部通过可选泛型参数使用 scatter/gather 输出。

同协议 SSE 无过滤器：reqwest Bytes → Hyper Frame，不解码 JSON、不解释 token。跨协议或装载 SSE filter：SSE decoder → 协议标准 Delta → 目标 encoder → filter chain → Bytes chain。

这里的零拷贝只指应用 payload 的共享/切片路径。网络栈、HTTP framing、TLS、协议转换仍可能复制。`sendfile` 适合文件输出；本项目主要是动态 HTTPS token 流，未提供不可用的 `splice` 宣称。若未来需要纯 TCP 明文转发，应单独定义不会触碰协议的 Linux splice fast-path，并独立验证取消和背压。

## 4. SSE 是请求生命周期的一部分

```text
upstream HTTP body
    → bounded incremental SSE decoder
    → provider StreamDecoder (per request)
    → Start / Text / ToolStart / ToolArguments / Usage / Finish / End
    → client StreamEncoder (per request)
    → ordered user event filters
    → zero-concatenation Bytes chain
    → downstream HTTP body
```

- `Finish` 与 `End` 分离，避免遗漏 OpenAI finish chunk 之后的最终 usage。
- OpenAI `[DONE]`、Anthropic `message_stop` 要求先出现合法 finish；检测截断并发送错误，而非假装正常结束。
- Gemini 以 finishReason + EOF 完成；没有伪造其原生协议并不存在的 `[DONE]`。
- OpenAI/Anthropic 终止标记到达后，不等待上游 socket 自行 EOF，可及时归还资源。
- 多个工具调用的 index 独立。Gemini 目标需要完整 functionCall 参数，所以按上限聚合；Anthropic 目标将多个并行参数流顺序化，第一个工具可流式输出，其余有界缓存至结束。
- 转换路径心跳只输出完整独立 comment 事件，不当成模型文本。透明直通不注入心跳，避免将 comment 插进半段 JSON。
- SSE `id`/`retry` 是 wire 元数据；codec 保留显式字段，不负责实现浏览器 EventSource 的重连/last-event-id 状态机。
- 请求体/普通响应有整体读取超时；SSE 空闲时间只计入等待上游期间，不把 downstream backpressure 算成 upstream idle。另有 stream 寿命检查与 transport 写阻塞超时；这些不是对任意慢速网络的硬实时保证。

## 5. 故障与安全

固定配置上游防止客户端任意指定 URL；禁重定向，避免带密钥跟随不可信 Location；不隐式读取 HTTP_PROXY。上游凭据按协议使用 bearer/x-api-key/x-goog-api-key，客户端 auth/cookie 不转发。

默认 loopback；外网部署必须另配认证和 HTTPS termination。原生插件未沙箱化。上游 API 错误不向客户端泄漏原始 body；流式失败不能更改已发送 200，只能显式错误事件或关闭传输。计费请求不自动重试，尤其已发出 token 后。

`on_finish` 逆序执行，能看到 Completed/Failed/Cancelled；不得阻塞或 panic。优雅退出停止 accept，通知连接 graceful_shutdown，超过 grace period abort 剩余连接，drop 上游和状态。平台信号在绑定监听之前注册，避免 healthz 可用后控制台信号还未安装的竞态。控制源返回错误和线程启动失败也会执行取消并 join 所有已启动 worker，不在第一个 join 错误后遗漏其余 worker。

Windows 的 Ctrl-C / Ctrl-Break / Close / Logoff / Shutdown 统一进入上述 drain；Close/Logoff/Shutdown 仍受系统强制退出期限约束，不能保证任意长 SSE 完成。`runtime::run_until` 接受宿主 Future，可桥接 Windows SCM STOP 或嵌入式应用取消，不安装 console handler，也不自带 SCM dispatcher。Windows 平台说明见 windows.md。

### 配置重载与默认路径

CLI 默认使用当前目录的 `restai.toml`，`-c` 可覆盖；运行时固定配置的绝对目录路径。`-s reload` / `--signal reload` 读取配置旁的 `.control.json`，经带随机令牌的 loopback TCP 向对应实例发起重载并等待确认。控制客户端不解析新 TOML、不读取上游密钥；服务端执行 `load_config`、脚本安装、密钥校验和每 worker Gateway 构建，再在单个 `RwLock<Vec<Arc<Gateway>>>` 写锁内替换所有快照。任一步失败都不发布。热路径仅在请求开始时短暂读锁克隆对应 worker 的 Arc，不跨 await 持锁。

连接 service 不捕获固定 Gateway，而是在每个请求开始时获取当前快照，所以已有 keep-alive 上的后续请求也更新。开始处理的请求及 SSE 继续持有旧 Gateway/插件，兼容的 transport 连接池按 worker 跨代际复用；已有连接不持续持有旧快照，但保留创建连接时的请求头及写阻塞超时。新旧快照共享同一组 admission、路由/origin 计数和 body 字节预算，禁止更改 `max_connections` / `max_inflight` / `max_reading` / `max_buffered_body_bytes`；`listen` / `workers` 也要求重启。其他请求配置随新快照生效；连接超时、CA 内容、HTTPS 分片数和建连上限均未变时复用该 worker 的所有上游 Client，缓冲尺寸和缓存数未变时复用缓冲池。脚本资源限额按代际独立，旧长流会延长旧资源寿命；连续重载可能暂时增加内存和连接池数量。

控制文件以 create_new 排他创建；Unix 权限 0600，Windows 继承配置目录 ACL。配置目录须可信且可写。正常退出按令牌核对所有权后清理，不自动删除残留，避免 PID 重用、启动竞态或误抢占其他实例。强杀后应人工确认实例退出再清理。控制通道消息有界、逐次处理；请求读写有超时，CLI 等待确认有总超时，超时不代表服务器未应用。当前未实现 SIGHUP、自动文件监视、控制通道跨用户授权或 worker 代际重启。旧 SDK `runtime::run` / `run_until` 不创建控制文件；`run_config` 才启用文件驱动重载。

## 6. 尚未实现与压测验收

后续可按优先级推进：

1. Linux 专机 epoll 验证、慢客户端/长流 soak test、分配计数和 RSS 曲线。
2. per-worker SO_REUSEPORT/CPU 亲和性对比，判断是否真的优于共享 listener。
3. 已实现固定维度 Prometheus、W3C trace/有界报告与可判定的首内容时间；完整 OTLP 客户端、逐 token TPOT 与更细 wait 分类仍可扩展，见 gateway-v2.md。
4. 已实现 model map、被动熔断/单半开探测、负载均衡与发送前 fallback；不自动重放已发送推理请求，主动背景健康探测不包含在本次实现。
5. 监听地址/worker 代际切换与跨节点配额；本机租户鉴权/准入/escrow 已实现，见 access.md。
6. 版本化 WASM 插件 ABI，以及 Responses API、多模态/推理协议扩展。

性能对标必须固定机器、Linux/内核版本、TLS、上游延迟、事件大小和并发度；分别测原始 SSE 与跨协议流。建议记录：RPS、活跃连接、TTFT p50/p95/p99、每 token 延迟、总 CPU、RSS、每事件分配数、慢读者下的资源回收。NGINX 只能与等价原始代理路径比较，不能把带 JSON 转换的路径直接与纯代理混比。

## 7. 参考来源与核对边界（2026-10-16）

- NGINX 官方 Development guide：Memory management / Buffer / Event loop / HTTP filters。
  `https://nginx.org/en/docs/dev/development_guide.html`
- Tokio/Mio 的本地依赖源码与文档：runtime reactor、非阻塞 readiness。
- OpenAI 官方 Python SDK ChatCompletionChunk 类型：
  `https://github.com/openai/openai-python/blob/main/src/openai/types/chat/chat_completion_chunk.py`
- Anthropic 官方 SDK raw_message_delta_event / message_delta_usage 类型：
  `https://github.com/anthropics/anthropic-sdk-python/tree/main/src/anthropic/types`
- Gemini 官方 GenerateContent API 地址：`https://ai.google.dev/api/generate-content`

本次能够读取 NGINX 开发指南及上述 OpenAI/Anthropic SDK 类型。OpenAI 文档页面被 Cloudflare 拦截，Anthropic 旧文档跳转非 API 内容，Gemini 页面请求超时；Gemini 实现仅按已有公开格式与本地 fixture 验证，未宣称实时官方契约或真实服务兼容性已验证。协议可能扩展，应以账户实际 API 和契约测试为准。

## 8. JSON / SSE 热路径后续优化

核心路径现已改为 simd-json SIMD tape 和借用字段；同协议请求避免 DOM/全量序列化，使用只读字段扫描与缓存 Bytes 字面量改写；SSE 支持 transport Bytes 切片、融合借用编码、固定 JSON 前缀与内联 buffer chain。上文的标准 Delta 是 SDK 语义模型，内置 text/arguments 热路径可以在同步融合回调内直接借用，不必须分配 owned Delta。完整策略、兼容说明和本机基准见 performance.md。


## 9. JS 协议、受限网络与计费观察

QuickJS 是可选扩展层，不替换标准 Rust 编解码器。JS/原生自定义协议均实现同一个 canonical 请求/响应/Delta 语义；自定义适配器两端同名时仍执行适配，而不是仅凭名称相同绕过用户代码。标准 Rust/Rust 组合继续走 borrowed fused transcode。

异步 companion 接口只在适配器/过滤器声明 asynchronous() 时使用；原同步 Rust ABI 不变。JS 会话相互隔离，流内保留状态；不共享一个全局 VM。出站 fetch 由宿主 reqwest 执行，受 origin/并发/次数/体积/时间约束，失败和取消释放正在等待的网络操作。当前使用可信进程内 bytecode cache 和惰性标准库，每会话仍创建独立 runtime/context 并执行模块顶层；没有可变上下文池。默认有界专用 JS executor 将初始化/JS CPU/同步宿主工作移出网络 worker，inline 可显式减少调度成本但会阻塞 worker。JSON state 留在 VM 增量计量，调用输入/结果直接对象桥接；宿主 JSON/标准协议/原生 SSE codec、批量钩子及订阅见 javascript-host.md。

on_billing 在上游成功响应/完整 SSE 事件、协议转换之前运行。累计 token 快照属于 RequestContext；billing-only 可以旁路观察但保持原 Bytes 转发，不强迫全量 DOM 或重编码。结算、可靠投递和外部 exactly-once 扣款不是此钩子的承诺。详细 API、安全和性能边界见 javascript.md。


## 10. NGINX 风格输出链与过载清理优化（2026-10-16）

固定上游 URL（包括 Gemini stream/non-stream URL）在 worker 初始化时准备，请求路径只克隆选中的 URL，不再重新解析/拼接。监听分流、全局 admission 和同步日志策略未在该历史阶段修改；后续分层 admission、body 预算及非阻塞日志见 README“上游性能与资源隔离”。

isolated JS 会话在 VM 创建之前，从所属 executor 的独立控制队列预留一个 cleanup slot。默认每线程仍最多 128 个排队工作 + 128 个在途工作；另有 256 个 cleanup reservations，覆盖活跃/创建中会话及待清理资源，满载 fail-fast。清理消息优先于普通工作接收，不增加无界后台队列。

VM 和 cleanup reservation 包装成同一个所有权对象，并一起经过初始化/调用结果的 oneshot。这不只保护普通 Session Drop，也覆盖普通工作队列满导致任务提交失败，以及结果已经就绪、接收方同时取消的竞态。close 使用预留控制通道并等待实际 VM 释放确认；inline 仍显式允许调用线程执行/销毁 VM。本机制不承诺在 executor 线程崩溃、进程强制退出或不可抢占宿主代码永久阻塞时仍有硬实时清理。

复现 HTTP framing 和合成 burst 对照：`python3 scripts/perf_gateway.py`；指定独立保存的旧二进制可加 `--baseline PATH`。详情见 performance.md。

## HTTPS transport 的有界并行

`gateway/engine/transport.rs` 为 gateway_runtime 内 CLI/embed 共用实现。默认单池；显式 HTTPS 分片为独立 reqwest Client，轮询不改变全局/路由/origin 准入。HTTP 固定选第一个池。每 worker/池代际的所有分片共享一个 connector semaphore，仅约束建连，不包裹 request.send 或响应体。已连接 H2 仍遵守 peer SETTINGS；增加连接数需要上游允许，不能把它解释成减少了单请求转换 CPU。兼容重载复用整个 Arc（包括游标、TLS 会话及建连限额），不兼容代际的新旧池会短暂叠加。

私有 CA 内容在准备时读取/比较，内容改变（即使路径相同）会创建新池，旧流保留旧池。connect timeout 从 connector readiness 后开始；排队由外层 upstream-header timeout 包含。没有引入计费 POST 的重试，也没有关闭 TLS/HTTP2 的安全限制。

转换 SSE 的协议终止不一定等于 HTTP END_STREAM。H2 终止后先消费至多 8 个已就绪尾帧，尚未结束则复用实例共享的有界 drain（默认 32 个任务、200 ms / 64 KiB，后台另限 1024 帧）；不等待未来 token、不延后已输出的 DONE、不为取消/流错误启动回收。达到上限则丢弃/reset，不提高依赖的小帧安全预算。此举降低正常终止产生的多余 CANCEL，但不保证任意高并发小帧突发都不会触发 H2 防护。

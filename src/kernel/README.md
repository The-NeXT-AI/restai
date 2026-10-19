# restai-kernel

CLI、网关 embed、客户端 embed 共用的唯一纯计算内核。不是代码快照，也不是通过 `include!` 引入其他 crate 的私有源码。

```text
restai (CLI/core) ── restai-gateway-runtime ──┐
restai-embed ─────── restai-gateway-runtime ──┼── restai-kernel
restai-client-embed (WASM / Rust / C FFI) ────┘
```

## 唯一实现的组件

```text
src/
├── lib.rs                 # 公开 SDK 兼容门面
├── codec/                 # buffer、JSON、SSE framing、有界 event batch
├── protocol/
│   ├── model/             # canonical 请求、响应、Delta 类型
│   ├── adapter.rs         # ProtocolAdapter / StreamDecoder / StreamEncoder
│   ├── builtin.rs         # WireProtocol、内置工厂及兼容 enum facade
│   ├── metering.rs        # 借用文本/函数工具计量证明
│   ├── transcode.rs       # 保留融合原生路径的 async companion
│   └── {openai,anthropic,gemini}/ # 每协议 request/response/stream/billing
├── billing/               # usage 累计快照、checked 定点估价、有界本地展示账本
├── client/                # 宿主配置、公开快照类型、客户端 Session 状态机
└── support/               # 统一错误与宿主注入的同步时钟作用域
```

协议不再埋在 codec 的实现目录中；`protocol` 与底层 wire framing/JSON 并列。`billing` 不包含原生
资金 journal，`client` 不创建网络请求或任务。根部 `billing/protocol/json/sse/buffer/events/clock/error`、
`Session/Pricing/BillingLedger` 等路径保持有效，均为同一类型的 re-export，不是复制实现。

默认三协议；`default-features = false` 可逐个启用 `protocol-openai` / `protocol-anthropic` / `protocol-gemini`。

## WASM 边界

不依赖 Tokio、Hyper、reqwest、socket、QuickJS、文件/配置加载、随机数源或日志运行时。
`http` 仅为头/状态类型，`url::Url` 仅解析 URL，`futures-util` 仅保留 SDK 的 future 接口，不创建 executor。
这是基于 std 的可移植 crate，不是 no_std；不代表所有 WASI/嵌入式目标都已验证。

时间戳由宿主传入。底层 `encode_response` / `stream_encoder` 默认使用确定性时间戳 0；需要真实时间时使用
`encode_response_at` / `stream_encoder_at`，或同步作用域 `clock::with_created`。后者是 thread-local 同步作用域，
**不能包裹异步 future 并期待在 await 期间保持时间上下文**。原生执行层在创建响应/encoder 时注入 epoch 秒；
客户端 Session 使用 `created_at`，JS adapter 自动填写宿主 Date.now。内核不读取 SystemTime。

## 性能约定

- 不用 WASM/C ABI 的 JSON 信封贯穿原生请求，Rust 入口直接使用同一类型和函数。
- 保留 borrowed SIMD JSON、原始请求切片改写、SSE `push_bytes_into`、fused `transcode_into`。
- BufferChain 保持 scatter/gather 与所有权语义，不为了统一接口先拼成 Vec。
- 协议在配置时注册，每个 stream 保持独立状态；不增加逐 token 的路由查找或跨运行时调用。
- 原生同协议无过滤/无计费路径保持不解析直通；客户端显式启用 usage 观察时才有解析成本。
- 所有逻辑上限不是进程 RSS 配额；宿主传输和跨语言边界的内存开销仍需独立管理。

`tests/json.rs` 保留零分配/原始内存共享检查，`tests/protocols.rs` 覆盖协议矩阵和 fused 流，
`tests/session.rs` 覆盖客户端生命周期/账单。`src/core/tests/shared_kernel.rs` 在编译期约束三入口类型相同。

```sh
cargo test --locked -p restai-kernel --all-features
cargo check --locked -p restai-kernel --all-features --target wasm32-unknown-unknown
python3 scripts/check_shared_boundaries.py
```

完整分层与性能验证说明见仓库 `docs/shared-kernel.md`。

完整目录职责与本轮验证见 [源码结构说明](../../docs/source-layout.md)。

Responses 与 typed media/operation 纯转换能力见 [多模态矩阵](../../docs/multimodal.md)。`protocol-openai` 同时启用 `openai-responses`；媒体 operation 的实际 HTTP/上传传输由宿主负责，不能直接放进聊天 Session。

Gemini Interactions：`protocol-gemini` 另启用 `gemini-interactions`，支持独立 JSON/SSE、文本/函数工具转换和原生 Agent 身份；资源操作需宿主传输。计量/状态/媒体等边界见 [Interactions 支持范围](../../docs/gemini-interactions.md)。

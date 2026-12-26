# 协议修复对照表

2026-12-23 · [二次复查和最新验证](protocol-recheck-2026-12-23.md) · [修复前的审计](protocol-audit-2026-12-23.md) · [159 份官方资料与校验值](protocol-audit-2026-12-23.sources.json)

本次按原报告的 42 个内置适配器逐项检查。全特性构建现在注册 46 项，包括 5 个对话协议、5 个 WebSocket 协议和 36 个端点操作。新增项为 `openai-response-compact`、`openai-realtime-calls`、`gemini-interaction-auth-tokens`、`gemini-live-interactions`。静态路由、Portal 目录、共享凭据和预付费路由各有准入条件。

## 升级前先看

- [根配置](../restai.toml)的两个入口改用 `anthropic/claude-sonnet-5-6`。调用方使用这个公开模型名。请核对账户权限和自己的定价表。该模型拒绝采样参数、显式思考预算、关闭思考、强制工具和 assistant 预填。见 [Sonnet 5.6 迁移说明](https://platform.claude.com/docs/en/models/sonnet-5-6/migration-guide)。
- 直接连接 Anthropic 官方主机时，网关默认选择 `2026-10-21`。原生客户端可显式指定 `2023-06-01` 或 `2026-10-21`，并传递格式合法的 beta 头。兼容主机默认沿用旧版本。版本规则与模型规则同时生效，覆盖 Messages 与 count_tokens。[根配置回归测试](../src/embed/tests/conformance.rs)直接加载两个默认入口并将主机切换到本地模拟服务，分别覆盖文本、工具、JSON、SSE 以及被拦截的采样参数。见 [Anthropic 版本迁移](https://platform.claude.com/docs/en/api/migration-2026-10-21)。
- OpenAI 官方 Videos、Gemini API 的 Imagen 与旧 Veo 路由在配置校验时会报错。保留历史适配器供兼容服务和本地模拟使用。图片可切换到 `gemini-images`，视频应通过原生 Interactions 用新模型的任务和用量结构接入，不能沿用旧任务 ID、计费或轮询约定。见[原报告的生命周期表](protocol-audit-2026-12-23.md#一模型和接口生命周期)。
- [Speech](https://developers.openai.com/api/reference/resources/audio/subresources/speech/methods/create) 与 [Translations](https://developers.openai.com/api/reference/resources/audio/subresources/translations/methods/create) 的计划关闭日分别为 2027-01-06 和 2027-02-26。[实时路由示例](../src/core/examples/live-protocols.toml)提供独立的语音及翻译 WebSocket 入口。迁移需要客户端改为[实时语音](https://developers.openai.com/api/docs/guides/text-to-speech)或[实时翻译](https://developers.openai.com/api/docs/guides/realtime-translation)的会话和音频帧。旧 HTTP 路由不会自动改写成实时会话。
- Rust 调用方如果直接构造 `GenerateRequest`，需要补 `openai_options: None` 或传入已验证的 OpenAI 选项。直接构造 `GatewayConfig` 时可用 `..Default::default()` 提供空的 `operation_defaults`。穷举 `Protocol`、`Operation`、`StopReason` 的代码要处理新增分支。序列化请求和旧 TOML 可省略新增字段。

## 审计探针与回归测试

| 编号 | 修复后行为 | 入口测试 |
| --- | --- | --- |
| L1 | Gemini Live 的 `IN_PROGRESS` 保持回合打开，允许追加输出。收到 `IDLE` 后完成，累计用量只结算一次。旧上游可省略状态，未知状态报错。 | [双向转换](../src/kernel/tests/realtime_conversion.rs)、[计量](../src/gateway_runtime/src/gateway/engine/websocket/tests.rs) |
| A1、A2 | 保留 `pause_turn`，识别 `schema_enforcement_failed` 并停止处理。支持引用块与增量。涉及重放、残缺内容或恢复令牌时需用原生 Messages，以免把中间结果当成完整响应。 | [内核回归](../src/kernel/tests/protocol_audit.rs)、[工具执行](../src/core/tests/server_tools.rs) |
| A3、A4 | 在出站前校验模型、版本、手动预算和用户引用。不能保留的推理摘要和历史控制会报错。原报告两条意外转发用例均断言上游调用数为零。 | [HTTP 协议矩阵](../src/embed/tests/conformance.rs)、[计数](../src/embed/tests/count_tokens.rs) |
| O1–O3 | Chat 与 Responses 间保留 metadata 和 safety_identifier。输出上限小于 16 时拒绝向 Responses 发起生成请求，计数请求不受影响。 | [内核回归](../src/kernel/tests/protocol_audit.rs)、[计数](../src/kernel/tests/counting.rs) |
| R1–R5 | 合成 JSON 和 SSE 复用请求中的工具、选择、并行设置与上限。补齐文本事件 logprobs、用量明细、stream_options 和三种未完成原因。空缺明细在 Responses 线上格式中填零，计量仍以源端证据为准。 | [内核回归](../src/kernel/tests/protocol_audit.rs)、[流及工具矩阵](../src/embed/tests/conformance.rs) |
| G1、G5 | 合成 Interaction 写入 RFC 3339 时间和可证明的缓存、思考用量。宿主提供时间，合成的 created 和 updated 使用同一快照。直接调用内核时用 encode_response_at 和 stream_encoder_at 传入 Unix 秒，否则缺省时钟为 0。 | [Interactions](../src/kernel/tests/interactions.rs) |
| G2 | 原生 GET 支持 stream 和 last_event_id。续跑令牌随原生请求和事件传输，跨协议不能保留令牌时拒绝转换。共享凭据需要单独的资源授权。 | [原生 HTTP 与重连](../src/embed/tests/interactions.rs) |
| G3、G4、G6 | 支持 XHIGH。提示被拦截且无候选时，JSON 和 SSE 生成安全终态。原生路径保留安全设置、缓存引用和签名，跨协议不静默剥离。 | [内核回归](../src/kernel/tests/protocol_audit.rs)、[HTTP 无转发断言](../src/embed/tests/conformance.rs) |
| I1、I2 | GPT Image 可省略 response_format。反向请求 GPT Image 时去掉该参数。支持内联单回合编辑和上传图片的 multipart 编辑，掩码、远程文件、部分图片事件等需要原生路径。 | [操作矩阵](../src/kernel/tests/operation_conformance.rs)、[多模态 HTTP](../src/embed/tests/multimodal.rs) |
| T1、D1 | 音色可按路由映射。Gemini 语音转换拒绝无法保留的速率、指令和流格式。CosyVoice 支持速率、指令和主动取消，取消后不再接收音频。 | [HTTP 语音桥](../src/gateway_runtime/src/gateway/engine/speech_bridge/tests.rs)、[双向语音](../src/kernel/tests/speech_streaming.rs) |
| C1 | Clairic 合并计算图片数与 PDF 文档数下界，最多 32 项，单项 4 MiB，请求体 16 MiB。实际渲染页数由上游判定。 | [Clairic](../src/kernel/tests/clairic.rs) |
| E1–E3 | Cohere 输入用途可来自明确路由配置。百炼文本向量按模型批量请求并校验、还原索引。多模态接口仍限制单文本。混合用量不计为纯文本，重排保留源用量，区分输入与计费 token，不推算 search_units。 | [检索用量](../src/kernel/tests/retrieval_usage.rs)、[批量与重排](../src/kernel/tests/protocol_audit.rs) |

## 配置和能力边界

[多模态示例](../src/core/examples/multimodal.toml)中的键对应实际路由路径。查询与建库的向量用途应分开设置。配置音色表后，只接受表内的源音色。

```toml
[operation_defaults."/convert/embeddings"]
input_type = "search_query"

[operation_defaults."/convert/speech"]
voices = { alloy = "Kore" }
```

- 直接用内核合成 Responses 时，先用原请求创建 `ResponseContext::new`，对 JSON 调用 `apply`，或在首个流事件前调用 `set_response_context`。网关和 ClientSession 会自动完成这些步骤。单独一份 Completion 无法还原工具定义。
- 普通 Realtime 会话可转发可恢复的错误。Responses WebSocket 允许带 stream_id 的单流错误，严格计量仍拒绝没有独立用量证明的多路并发。Gemini Live Interactions 使用独立握手，不能混用旧的 setup 事件。[Google 接入说明](https://aistudio.google.com/docs/live-api/live-interactions.md)
- OpenAI Live 的 [attach](https://developers.openai.com/api/reference/resources/live/sideband-websocket) 和 [fork](https://developers.openai.com/api/reference/resources/live/fork-websocket) 使用宿主固定授权的上游会话路径。attach 可接收同一会话的事件回放，fork 首帧只提供 session 覆盖项并继承模型。[Realtime calls](https://developers.openai.com/api/reference/resources/realtime/subresources/calls/methods/create) 提供 multipart SDP 创建和应答，后续媒体、动态会话归属和 SIP 管理由宿主承担。未开放共享密钥下任意会话的管理权限。
- MCP 的图片、音频、资源和链接作为有限长工具结果 JSON 传递。网关不抓取链接，不执行附件。OTLP 连接失败按已有重试上限加入随机退避，保留 Retry-After。SystemOne、S3 和各兼容厂商扩展沿用原生通路。`/v1/models` 仍返回网关授权目录。
- 本次验证使用本地模拟服务、官方样本和构建产物。未调用生产供应商，未实测模型权限、真实账单、PDF 渲染、WebRTC 媒体连通或各厂商全部模型组合。

## 复验

首轮修复后的工作区全特性测试通过 1,352 项，失败 0 项。按仓库标注跳过 9 项，其中 6 项为手动性能基准，另 3 项是崩溃恢复测试通过父进程调用的子进程入口。JavaScript 取消连接用例另连续通过 20 次。WASM 基线版与 SIMD 版各通过 47 项，Python CI 测试通过 80 项。协议样本、共享边界、12 份配置以及内核关闭默认特性和单独启用五种协议的编译检查均通过。部分精简构建会报告未使用函数警告。

```sh
cargo test --locked --offline --workspace --all-features --no-fail-fast -- --test-threads=3
python3 .github/ci/check_protocol_fixtures.py
python3 .github/ci/check_shared_boundaries.py
python3 -m unittest discover -s .github/ci -p 'test_*.py'
cargo run --locked --offline -p restai -- --check
```

以下两组命令分别生成基线和 SIMD 构建，然后在 Node 中调用相应的实际 WASM。运行前需要 `wasm32-unknown-unknown` 目标和与锁文件匹配的 wasm-bindgen CLI。

```sh
bash src/client_embed/scripts/build.sh
node --test src/client_embed/tests/js.test.mjs src/client_embed/tests/conformance.test.mjs
CLIENT_EMBED_SIMD=1 bash src/client_embed/scripts/build.sh
RESTAI_WASM_ARTIFACT="$PWD/target/client_embed/simd" node --test src/client_embed/tests/js.test.mjs src/client_embed/tests/conformance.test.mjs
```

原审计包的 Rust 探针按旧行为编写，部分分支对预期成功的结果调用了 `unwrap()`。修改后这些分支会主动拒绝请求。复验时以[协议回归测试](../src/kernel/tests/protocol_audit.rs)和[原生 HTTP 测试](../src/embed/tests/conformance.rs)为准。修复后探针单独保存，增加了错误断言、响应上下文与路由用途样本，未改动原审计包。

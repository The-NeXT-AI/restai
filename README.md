# restai

使用 Rust 实现的 **SSE-native AI Gateway**。借鉴 NGINX 的 worker/event loop、显式状态机、请求生命周期和 buffer chain/filter chain，内置 OpenAI Chat Completions / Responses、Anthropic Messages、Gemini GenerateContent 的常用协议转换，并提供图片、音频、视频等非聊天端点适配。

这是可运行、可测试的初版，不是 NGINX 完整替代品，也不宣称已达到其性能或生产成熟度。业务 Rust 实现保持 `#![forbid(unsafe_code)]`；可选 JS 引擎的 vendored C/FFI 补丁含底层 unsafe，见 `vendor/README.md`。

## 共享内核与三个入口

- `src/kernel`：唯一协议/JSON/SSE/billing/费用与客户端 Session 实现，可独立编译 WASM。
- `src/gateway_runtime`：CLI 与 embed 共用的唯一原生请求引擎、插件 SDK、资源预算与宿主控制。
- `src/core`：独立服务/CLI 的监听、worker、进程信号与控制文件入口；保留原 `restai::*` SDK 路径。
- `src/embed`：宿主网关入口与框架挂载；不再维护独立请求编排或 usage 提取。
- `src/client_embed`：客户端 Rust/WASM/FFI 入口；不依赖 native runtime，不再维护 codec 同步副本。

更多接入信息见 [内核](src/kernel/README.md)、[网关 Embed](src/embed/README.md) 和 [客户端 SDK](src/client_embed/README.md)。

## Jev / TypeSafe System One

新增 `typesafe-systemone` 原生结构化决策端点，由独立 `protocol-typesafe` feature 启用并包含在默认协议集合。支持 JSON、图片 multipart、官方 opt-in 请求头、客户端 BYOK 与可选 token 费用估算，typed answers/usage 原样返回，不伪装成聊天协议。示例见 `src/core/examples/typesafe.toml`。

## Cloudflare Workers AI Clairic

`cloudflare-clairic` 是原生 `POST` JSON 端点，由 `protocol-cloudflare` feature 启用（包含在默认协议集合）。将 `src/core/examples/clairic.toml` 中的 `YOUR_ACCOUNT_ID` 替换为 Cloudflare 账户 ID，设置 `CLOUDFLARE_API_TOKEN`，再运行：

```sh
cargo run --locked -- --config src/core/examples/clairic.toml
curl http://127.0.0.1:8080/v1/clairic \
  -H 'Content-Type: application/json' \
  -d '{"state":"Invoice INV-2291, total 1080 USD.","fields":{"invoice":{"type":"text"},"total":{"type":"number","unit":"USD"}}}'
```

同一协议支持 `clairic` 和 `clairic-flash`；Workers AI REST 的 URL 和 `upstream_model` 要选同一个模型。网关仅改写固定模型选择器，透传 `fields`、内嵌图片、PDF 和 `options`，并保留成功响应原有的 `answers`、置信度和 `result` 封装。

按上游最终 `usage.input_tokens` 估价；它已包含重复处理的状态/媒体及重试，不再叠加 `passes`、`image_tokens` 或其他拆分。`usage.output_tokens` 仍记录，但价格必须为零。静态密钥用 `[[observability.operation_prices]]`（按上游 origin、协议和模型匹配），直接 BYOK 用 `[[byok.prices]]`。没配价或缺乏可信用量时，费用留空。费率由部署者配置，不随厂商促销自动切换。上述两种价目只产出成本报告。Jev、Clairic 和 Flash 的本机预付使用[独立的销售合同](src/core/examples/billing-multimodal.toml)。Clairic 不支持 SSE、multipart 或聊天/Jev 转换。

## Gemini Interactions API

新增独立 `gemini-interactions` 适配器（由 `protocol-gemini` 启用），支持模型/Agent 原生 JSON/SSE、无状态文本/函数工具双向转换，以及 get/delete/cancel 资源路由。它使用 `/interactions`、JSON model/agent 和 `step.*` SSE，不复用 GenerateContent 格式。状态归属、严格财务计量、媒体/思考等转换及流恢复保持明确边界。离线配置示例为 `src/core/examples/gemini-interactions.toml`。

## HTTP → WebSocket 语音桥接

每次 HTTP 请求对应一个非流式任务。`openai-transcriptions → dashscope-asr-ws` 接受单声道 PCM16 或 WAV，可返回 JSON、文本、SRT 和 WebVTT。字幕需要 Paraformer 返回每个最终句的起止时间。`openai-speech → dashscope-tts-ws` 支持 PCM、WAV、MP3 和 Ogg Opus，省略 `response_format` 时默认 MP3。`gemini-speech → dashscope-tts-ws` 支持 PCM、WAV 和 8 kHz G.711。

CLI 与 Embed 共用执行器。本机 `access.accounting` 按识别时长、合成字符数或终态输入输出 token 结算。每个任务只选一份合同，与普通请求共用余额和 WAL。语音 TPM 仅适用于 token 合同。见[桥接示例](src/core/examples/speech-bridge.toml)、[单价配置](src/core/examples/speech-bridge-billing.toml)和[分项配置](src/core/examples/billing-multimodal.toml)。

## 原生 WebSocket 实时语音识别 / 合成

复用 `dashscope-asr-ws` / `dashscope-tts-ws` 作为两端协议，支持 WS 二进制 PCM 实时识别、原生中间结果回传、分段文本 TTS 与 PCM、MP3、Ogg Opus 音频即时输出。兼容 ASR token 元数据和最终累计 usage，不新增模型专用后端；原有 HTTP 桥接保留。CLI / Embed 共用鉴权、限额、取消和本机单位计费。见 [配置](src/core/examples/speech-websocket.toml)、[本机计费配置](src/core/examples/speech-websocket-billing.toml) 与 [客户端示例](src/core/examples/speech_websocket.py)。

## 原生 WebSocket 与实时模型

支持 `openai-responses-ws`、`openai-realtime`、`openai-live`、`gemini-live` 和 `gemini-live-interactions` 原生 WS/WSS 会话；可显式让原生 Responses 同一路径兼容 HTTP JSON/SSE 和 WebSocket。支持 OpenAI Realtime ↔ Gemini Live 的手动回合文本/音频/普通函数转换，五种 WS 协议均可挂载 Rust / JavaScript WS filters。CLI 与 Embed 共用执行和本机余额冻结/模态精确定价/持久账本；实时转换在 Rust 内核完成，不用 SSE 伪装双向语音。付费模式具有明确回合、usage 证据和额外费用限制，尚不是所有 Live/VAD/工具/Portal 功能的完整实现。见 [原生离线配置](src/core/examples/websocket.toml) / [跨协议+插件示例](src/core/examples/websocket-cross.toml)。

## Responses 与多模态端点

已加入 typed 图片/音频/视频/文档内容、Responses JSON/SSE，以及图片生成/编辑、语音/转写/翻译、视频异步资源、embeddings/rerank 的原生端点；部分图片/语音/嵌入场景支持显式跨协议转换。**不是 LiteLLM 全供应商或所有 Responses 特性的跨协议对等实现**；状态归属、媒体单位计费和无等价字段采用失败关闭。

本地示例见 [multimodal.toml](src/core/examples/multimodal.toml)。

本机 `access.accounting` 支持 OpenAI / Veo 视频按秒定价、共享余额冻结、持久任务归属、幂等创建和结算。提供额外可信终态用量的兼容上游还可按组合时长、生成 token 或输入输出分项计价。Portal v3 可通过[协商后的计量规范](docs/billing-design.md#107-portal-分项结算与流式证据)绑定一条异步任务，由 Portal 核销。离线配置见[视频单价](src/core/examples/video-billing.toml)和[视频分项](src/core/examples/billing-multimodal.toml)。

音频可通过 S3 预签名 PUT 直传；视频内容可有界分片写入私有 S3 并返回预签名 GET。支持自定义兼容 endpoint / region / 寻址 / 临时凭据，默认不启用。配置示例见 `src/core/examples/s3-media.toml`。

## 官方协议契约测试

[按协议查询参数报错原因和网关补偿规则](docs/protocol-parameter-errors.md)。[协议二次复查](docs/protocol-recheck-2026-12-23.md)列出 46 个适配器的参数映射、保留限制与验证结果。[上轮修复对照表](docs/protocol-compatibility.md)列出了版本选择、语音和检索路由设置、历史兼容端点与实测范围。[实时接入示例](src/core/examples/live-protocols.toml)包含 Realtime、翻译、WebRTC 和 Gemini Live Interactions。

CI 校验五种聊天协议的独立 fixtures，并运行协议转换、本地 HTTP 和实际 WASM ABI 测试。这些离线测试不等于厂商兼容认证。

```sh
python3 .github/ci/check_protocol_fixtures.py
cargo test --locked -p restai-kernel --all-features --test conformance --test operation_conformance
```

## 目录结构

```text
.
├── Cargo.toml          # Cargo workspace 与共享构建配置
├── Cargo.lock          # workspace 共用的依赖锁文件
├── src/
│   ├── kernel/         # 可移植协议、JSON/SSE、计费和客户端状态机
│   ├── gateway_runtime/ # CLI 与 Embed 共用的原生请求执行和插件宿主
│   ├── core/           # 独立 CLI、监听器和兼容 SDK 门面
│   ├── embed/          # 网关嵌入式入口
│   └── client_embed/   # 客户端 Rust/WASM 及 ffi/ C ABI 入口
├── .github/            # CI、发布工作流及配套工具
└── restai.toml         # 默认运行配置
```

`src/core` 是默认 workspace 成员，crate 与二进制名称仍为 `restai`。下文命令均在仓库根目录执行；构建产物统一位于根目录的 `target/`，也可通过 `cargo ... --manifest-path src/core/Cargo.toml` 显式选择核心 crate。

请求执行、治理与插件实现归属 `src/gateway_runtime`；协议、缓冲、JSON/SSE 与计费逻辑归属 `src/kernel`。`src/core` 只保留 CLI、监听器/worker 与兼容 SDK 门面，`lib.rs` 继续导出原有 SDK 模块路径，不维护重复实现。

## 协议模块：按需编译、独立注册

每种协议是独立的静态模块，位于 `src/kernel/src/protocol/{openai,anthropic,gemini}/`，各自维护请求、响应、SSE 状态机、用量提取和 HTTP 规则。共享层只提供 canonical 类型、SIMD JSON、SSE framing 与借用输出支持，不再在每个 token 上切换三套协议分支。这里是 **Cargo feature 控制的 Rust 源码模块**，不是独立 crate 或运行时 `.so` 插件。

默认启用三个聊天协议、TypeSafe System One、Cloudflare Clairic 和 JavaScript；本地 tokenizer 默认不编入，需要时显式添加 `--features local-tokenizers`。裁剪构建示例：

```sh
# 仅 OpenAI，不包含其他协议或 JavaScript
cargo build --locked --release --no-default-features --features protocol-openai
# 仅 OpenAI + Anthropic，可双向转换
cargo build --locked --release --no-default-features --features protocol-openai,protocol-anthropic
# 三协议原生版本，不包含 JavaScript
cargo build --locked --release --no-default-features --features protocols
# Gemini + JavaScript（宿主标准协议 API 也只支持已编译的 Gemini）
cargo build --locked --release --no-default-features --features protocol-gemini,javascript
# 纯核心：由嵌入式入口注册用户自己的 Rust 协议
cargo build --locked --release --no-default-features
```

**注意行为变更**：此前单独的 `--no-default-features` 仅移除 JS；现在同时移除内置协议。要保留之前的“三协议无 JS”构建，请增加 `--features protocols`。未编译的内置协议不会被注册；配置或 JS 宿主引用它们时明确报错。纯核心 CLI 若没有配置可用的自定义协议，不能运行使用内置协议的默认配置。

SDK 可不安装全部已编译模块：

```rust
use restai::{plugin::Registry, protocol::openai};
use std::sync::Arc;

let mut registry = Registry::default();
registry.register_adapter(Arc::new(openai::Adapter)).expect("unique adapter");
// 仅安装 OpenAI；可传给 Gateway::new / runtime::run_until。
```

依赖配置可写为 `restai = { path = "src/core", default-features = false, features = ["protocol-openai"] }`。Cargo features 是可加的；其他依赖若启用默认 features，最终仍会合并进更多模块。`Registry::builtins()` 只安装当前编译启用的模块；`BuiltinAdapter(WireProtocol::...)` 和原有公开 SDK 路径保留兼容。静态模块不是安全隔离边界。

性能路径保留：路由准备阶段解析适配器/URL/固定鉴权头；原始 Bytes 透传、SIMD 借用解析、融合 `transcode_into`、有界状态/背压与 buffer chain 不变。没有新增按 token 注册表查找、全局锁、队列或 boxed Future。

## OpenTelemetry 与性能上报

可选 `otel` feature 为 CLI/embed 提供实例级 OTLP/HTTP Traces、Metrics，以及 Duration、TTFT、TTFB、TPS 和条件式 TPOT 估算。默认关闭；保留原有 Prometheus、JSONL 和 Observer。开发示例见 `src/core/examples/otel.toml`。

## 下载与发布

发布时在 `main` 手动运行工作流（`gh workflow run release.yml --ref main`），产物构建和校验通过后发布唯一版本。提供 **Linux / macOS / Windows 的 x64 和 ARM64** CLI、网关 Rust Embed、客户端 C ABI 动态/静态库，以及 baseline/SIMD WASM/JS 和 Cargo source SDK。每个版本附构建来源、版本/target 信息和 SHA256 校验和。Rust 网关 Embed 不冒充稳定 C ABI；一般 Cargo 集成优先使用 source SDK。构建和校验流程见 [发布工作流](.github/workflows/release.yml)。

## 快速开始：不需要真实 API 密钥

Rust 1.88+；已生成 `Cargo.lock`，建议使用当前 stable。

```sh
# 终端一：本地 Anthropic mock 上游
cargo run --locked --example mock_upstream
# 终端二：启动双 worker 网关
cargo run --locked -- --config src/core/examples/local.toml
# 终端三：OpenAI 格式请求，实际走 Anthropic Messages 流式转换
curl -N http://127.0.0.1:8080/v1/chat/completions \
  -H 'Content-Type: application/json' \
  -d '{"model":"local-alias","messages":[{"role":"user","content":"hello"}],"max_tokens":128,"stream":true,"stream_options":{"include_usage":true}}'
```

去掉 `stream: true` 可验证普通 JSON 响应转换。`GET /healthz` 提供进程存活检查，不验证上游连通性。

## Windows

在 PowerShell 中同样可以运行上面的 `cargo run` 命令；直接运行编译产物时名称是 `restai.exe`。请求示例建议使用 `curl.exe`，不要依赖旧版 PowerShell 的 `curl` 别名；Bash 多行命令的 `\` 不适用于 PowerShell。

```powershell
cargo build --locked --bins --examples
python -m unittest discover -s .github/ci -p "test_*.py"
python .github/ci/smoke.py
# 接入真实上游时设置环境变量：
$env:ANTHROPIC_API_KEY = '你的密钥'
```

Windows 已禁用监听端口的 `SO_REUSEADDR`，注册 Ctrl-C / Ctrl-Break / 关闭控制台等退出事件；smoke 使用独立进程组发送 Ctrl-Break，验证活跃 SSE 的 drain，而不是用强杀冒充优雅退出。服务宿主可通过 `runtime::run_until` 接入自己的停止通知；当前二进制不是直接安装到 SCM 的 Windows Service。

## 接入真实上游

先编辑配置中的模型名为账户可用的模型，配置里的模型仅是示例，不保证可用性或代表最新型号。

```sh
cargo run --locked -- --check
export ANTHROPIC_API_KEY='你的密钥'
cargo run --locked --release
```

- `restai.toml`：OpenAI 客户端 → Anthropic，同时提供原生 `/v1/messages` 入口；两者使用公开模型名 `anthropic/claude-sonnet-5-6`。
- `src/core/examples/openai.toml`：Anthropic 客户端 → OpenAI。
- `src/core/examples/gemini.toml`：OpenAI 客户端 → Gemini；自动切换 `:generateContent` / `:streamGenerateContent?alt=sse`。Gemini 模型由 URL 决定，不设置 `upstream_model`。
- `--check`：验证语法、协议、路由和资源配置，不要求密钥环境变量存在；实际启动会校验。
- 非 loopback 监听必须配置 `access` 或 `gateway_api_key_env = "RESTAI_API_KEY"`，否则 `--check`、启动及重载都拒绝；旧单密钥客户端发送 `Authorization: Bearer ...`。默认仍仅绑定 loopback；下游 HTTPS 建议由 NGINX/Caddy/负载均衡器终止。
- 只有确实由可信反向代理完成认证、且后端端口不对不可信网络开放时，才显式设置 `allow_unauthenticated = true`。该开关默认 `false`，不会禁用已经配置的网关认证；它仅属于独立监听器配置，不加入 embed 的 `GatewayConfig`。宿主传入自有 listener 时同样检查实际绑定地址。

`upstream_url` 必须是完整固定 API endpoint。默认上游密钥从环境读取，不转发客户端的 Authorization、Cookie 或任意请求头；显式启用 BYOK 的路由仅提取指定凭据，按目标上游协议重新构造认证头；禁用重定向和环境代理。上游错误保留 4xx/5xx 和 Retry-After，并在最多读取 16 KiB / 200 ms 后提取 JSON 中的 `error.message`、字符串 `error` 或 `message`，遮蔽已知凭据、限制消息长度后放入客户端协议的错误体；空白、非 JSON、过大、压缩或读取失败的错误体回退为包含上游 HTTP 状态的说明，不透传原始 metadata/HTML，也不盲目重试计费请求。

### 跨协议请求字段和兼容模式

跨协议转换默认采用宽松策略。网关先保留目标支持的设置，再应用已有的本地补偿。五种内置文本协议之间会跳过无对应能力的可选参数和未知顶层扩展，不会把这些键照搬给上游。多候选请求只生成一条结果，不重复调用上游。正文、工具参数、Schema 和媒体数据不会按扩展字段清理。原生透传、鉴权、资源归属和计费校验保持原有规则。

需要严格转换时，在 TOML 文件顶部、首个表之前设置 `strict_protocol_conversion = true`。Rust 网关和客户端的配置也提供同名布尔字段。直接调用单个协议的解码器或编码器仍校验该端的字段。详见[各协议仍会报错的参数与降级结果](docs/protocol-loose-errors.md)和[严格模式对照](docs/protocol-parameter-errors.md#默认宽松转换)。

宽松转换可能改变交付方式。前台请求的 `store:true` 按无状态处理，不能依靠返回 ID 续写。图片 URL 请求可降为内联数据，OpenAI 语音转 Gemini 时未指定格式默认返回 WAV。OpenAI 向量转 Cohere 时若请求和路由都未指定 `input_type`，默认采用 `search_document`，查询向量请指定 `search_query`。

需要转发上游特有的字段时，可以在固定入口的 `[[routes]]` 之后按精确 `path` 加规则。以下示例将 Anthropic Messages 转到 Qwen Chat Completions。

```toml
[request_fields."/v1/messages"]
forward = ["chat_template_kwargs"]
drop = [
  "/metadata",
  "/context_management",
  "/system/*/cache_control",
  "/messages/*/content/*/cache_control",
]
```

- `forward`：只接受顶层字段名。把这些字段暂时取出，常规转换成功后以原字段名、原 JSON 值加到上游请求。上游必须支持该字段；如果与转换生成的字段冲突，拒绝请求，不覆盖。
- `drop`：转换前删除指定的 JSON 对象字段。路径以 `/` 开头，`*` 只匹配数组中的元素（不能放在末尾）；不存在的字段不报错。未配置的字段按当前转换策略处理。
- 只处理请求 JSON，不处理 HTTP headers、响应或 SSE。不能覆盖模型、流式、token 上限等网关控制字段。规则配置在固定内置跨协议推理路由上，不能与该路由的模型调度、BYOK 或启用的 access、Portal、服务端工具共用。
- 联邦边缘的跨协议入口和共享模型指向相同的 OpenAI Chat Completions 上游时，规则会随模型目录自动同步。中心需要配置相同路径和客户端协议的入口。客户端在该入口选择联邦模型后，中心在转换前使用该节点为此模型发布的规则。本地上游、其他节点和其他入口各用自己的规则。
- 直连 peer 和反向 WSS 共用目录同步。更新规则或切换边缘上游后，中心在下次成功刷新目录时收到变更。联邦两端都需要支持此功能，旧版本仍可读取原有模型目录。

Messages → Chat Completions 支持文本型的内联 `messages[].role = "system"`，保留它在对话中的位置。顶层 `system` 仍作为开头的系统提示。带 `is_error: true` 的工具结果继续作为对应的 `role: "tool"` 消息转发，其文本内容是包含 `status: "error"` 和原始 `output` 的 JSON。Gemini GenerateContent 和 Interactions 只支持全局系统提示，因此会拒绝无法保留内联系统消息顺序的请求。

Claude Code 接入本地 Qwen 的配置见 [claude-code-qwen.toml](src/core/examples/claude-code-qwen.toml)。该示例丢弃不能直接交给本地 Chat API 的 Anthropic 缓存、上下文管理和思考控制字段；这不会替 Qwen 自身开启或关闭思考。

- 与 Qwen 配套的 Claude Code profile 建议设 `ENABLE_TOOL_SEARCH=false`，由客户端发完整工具定义。宽松转换可直接发送已提供定义的工具。仅有 `tool_reference` 时无法还原完整参数和实现。
- Claude Code 有时会给无签名的思考历史补 `signature: ""`；桥接时保留思考文本，将空串视为无签名。跨协议宽松转换保留可表示的思考文本，跳过供应商私有签名和 `redacted_thinking`。需要回放签名时使用原生路由。
- `safeguards` 依赖原生上游的权限分类器，不可转发到 Chat 或通过字段规则删除后继续。需要此能力时使用提供该分类器的原生 Messages 路由。

### Codex CLI 接入 Qwen

用 [codex-qwen.toml](src/core/examples/codex-qwen.toml) 启动网关。示例把 `/v1/responses` 转换为本地 Qwen 的 Chat Completions，使用默认构建的 JavaScript 功能。

```sh
cargo run --locked -- --config src/core/examples/codex-qwen.toml
```

把以下配置保存到 `~/.codex/restai.config.toml`，再用 `codex -p restai` 启动。

```toml
model = "Qwen/Qwen4-35B-A3B"
model_provider = "restai"
model_reasoning_summary = "none"
web_search = "disabled"

[features]
apps = false
plugins = false
multi_agent = false
multi_agent_v2 = false

[model_providers.restai]
name = "RestAI"
base_url = "http://127.0.0.1:18907/v1"
wire_api = "responses"
supports_websockets = false
```

这条路由支持流式回复、普通函数工具调用和工具结果回传。使用此 profile 时也应关闭会发送命名空间工具的 MCP 服务。过滤器针对 Codex 的无状态请求处理加密推理选项，并在回传时去掉推理历史中的空占位字段，保留可见的推理摘要。CLI 可能提示模型目录格式不匹配，配置中的 `model` 用于显式选择模型。

### 推理限流重试

`inference_retry` 按字段合并配置，优先级依次为模型路由、实际出站协议、全局默认。内置默认关闭，开启时默认最多重试两次，`max_retries` 不含首次请求，设为 `0` 时直接返回。下面的模型路由引用已配置的 `openai-direct-responses` deployment。

```toml
[inference_retry.defaults]
enabled = false
max_retries = 2

[inference_retry.protocols."openai-responses"]
max_retries = 1

[[routing.models]]
path = "/v1/responses"
model = "gpt-6-luna"
deployments = ["openai-direct-responses"]
retry = { enabled = true, max_retries = 2 }
```

目录发布也可在同一条模型记录传入 `retry`。使用 provider/model 简写时，模型条目支持 `{ model = "provider/model", retry = { enabled = true } }` 形式。

只有响应头为 HTTP 429 且错误码可确认为临时限流的普通 HTTP 推理请求才会重发。默认退避遵守上游 `Retry-After` 和熔断冷却，在同一部署重新通过准入。分层策略可显式启用 [独立额度域切换](docs/routing-scheduler.md)，仅适用于已确认生成前拒绝、相同上游模型和独立账户的静态凭据路由。重试窗口从首次临时限流响应起最多 8 秒，同时受原响应头超时约束。超预算时把限流结果返回给调用方。响应已经开始发送时、持久额度错误和联邦转发请求走原有处理。跨网关调用请在直连模型上游的网关配置，调用方的尝试次数也应计入端到端预算。

两种可选的凭据配置都以精确的 `完整上游 URL#上游模型` 为键，值为凭据引用（CLI 中为环境变量名）。`[upstream_api_key_env]` 替换匹配路由或部署的 `api_key_env`；`[upstream_key_env]` 不替换主密钥，仅为使用静态凭据的 HTTPS OpenAI 上游添加 `X-RestAI-Upstream-Key` 请求头，不适用于 BYOK。

## 无公网边缘：反向 WSS 联邦

如果中心无法主动连接边缘、但边缘能出站访问中心，可用内置反向 WSS，不需要 frp、中继进程或边缘入站端口。业务客户端仍访问中心的 `/v1/models` 和 `/v1/chat/completions`。现有直连 peer 继续使用 `url`，同一中心可同时配置两种 peer。

**中心**（导入边缘模型；示例片段，仍需正常配置中心入口鉴权）：

```toml
[federation]
node_id = "center"

[[federation.peers]]
id = "edge-b"
import = true
import_model_alias_prefix = "edge-b/"
dial_token_env = "EDGE_B_FEDERATION_TOKEN"

[federation.peers.reverse]
token_env = "EDGE_B_TUNNEL_TOKEN"
data_connections = 2           # 1–8，默认 2，与边缘一致
streams_per_connection = 16    # 正整数，默认 16；不含控制通道
```

**边缘**（另行配置可达的本地或内网上游；把 `local-model` 换成已配置的模型 ID）：

```toml
[federation]
node_id = "edge-b"

[federation.reverse]
center_url = "wss://center.example.com/_restai/federation/v1/tunnel"
token_env = "EDGE_B_TUNNEL_TOKEN"
data_connections = 2

[[federation.peers]]
id = "center"
share = true
share_models = ["local-model"]
accept_token_env = "EDGE_B_FEDERATION_TOKEN"
# 启用 access 或 Portal 时还应设置 service_key_env。
```

- 联邦目录、模型路由和部署总数没有固定条数上限。目录收发遵循各端的 `max_response_bytes`，发送时也占用 `max_buffered_body_bytes`。大目录部署需为两端留足内存。
- 两端分别配置相同的隧道密钥和联邦密钥；两把密钥必须不同。为每个边缘独立生成密钥。默认只允许目录和 Chat Completions（普通 JSON 与 SSE）。可另行授权下文的原生 Responses WebSocket。隧道不开放管理、任意 URL、端口转发、Realtime 或 HTTP Responses。`edge-b/local-model` 是客户端在中心请求时使用的模型名。
- 中心现有 HTTPS 入口须对 `/_restai/federation/v1/tunnel` 转发 HTTP/1.1 WebSocket Upgrade、`Authorization`、子协议和 `X-RestAI-*` 握手头；建议代理空闲超时至少 60 秒。外部使用 `wss://`；`ws://` 只允许边缘配置为 IP loopback 测试地址。私有 CA 在边缘用 `upstream_ca_file` 加入信任，仍校验证书名。
- 每个边缘一条控制连接、若干条数据连接；每条连接承载有界的 HTTP/2 流。控制断开时目录立即失效，同一会话的数据连接关闭；单条数据连接断开不影响其他数据连接。边缘退避重连，中心重新拉取目录，不重放已发出的请求。连接离线或池满时，新调用返回 `503`；已开始的 SSE 在连接中断时终止。
- 对反向隧道透传的固定长度 Chat 响应，边缘在最后一块正文上设置 HTTP/2 结束标记。中心也兼容旧边缘单独发送的结束帧。读满声明长度后，中心最多再等待 `body_timeout_secs` 秒确认流结束，超时或尾部异常时终止响应。详见[长连接稳定性复测](docs/benchmarks/federation/stability/README.md)。
- 隧道池由中心**进程内**的 workers 共享。首版不跨中心进程共享会话：一个边缘的控制连接、数据连接及对它的推理请求需落到同一中心进程。常驻隧道连接也占用中心 `max_connections`，部署时与业务连接一起预留容量。

### 原生 TCP + TLS + HTTP/2 反向联邦

中心可以同时接受 WSS 和原生 TLS 连接。边缘通过 `center_url` 选择一种传输。两种方式都由边缘出站连接，中心通过 HTTP/2 发起调用，共用节点身份、目录、会话、流配额和重连逻辑。旧 WSS 配置继续生效。先升级中心，再逐个切换边缘。切换传输会重连，建议先排空请求。

在中心配置中增加独立的四层监听，证书链与私钥均为 PEM，相对路径按配置文件目录解析。

```toml
[federation.tls]
listen = "0.0.0.0:9443"
cert_file = "center-chain.pem"
key_file = "center-key.pem"
```

边缘将已有 `[federation.reverse]` 的 `center_url` 改成 `"tls://center.example.com:9443"`。必须显式指定端口，证书需匹配主机名或 IP。私有 CA 可用顶层 `upstream_ca_file` 添加信任，该设置也适用于业务上游的 HTTPS/WSS。支持原有 HTTP CONNECT 和 SOCKS5 代理。不会自动降级到明文或切换到另一个地址。

- 原生监听仅用于节点注册和反向 HTTP/2，使用 ALPN `restai-federation-h2-v1`。它不提供客户端 API。负载均衡需使用 TCP 透传，同一节点的连接与对应业务请求仍须落在同一中心进程。
- CLI 启动和 `--check` 会读取证书与私钥。重载后新连接使用新证书，增加、删除或修改监听地址需要重启。仅修改目录轮询周期、陈旧时间不会中断现有隧道流。撤销节点或更换隧道凭据会关闭连接。
- 两种隧道均占用中心 `max_connections`。同一节点只建立一套会话。使用 WSS 时仍需转发前述 Upgrade 和握手头。

### Codex 通过反向隧道使用 Responses WebSocket

可直接复制[中心示例](src/core/examples/federation-codex-center.toml)与[边缘示例](src/core/examples/federation-codex-edge.toml)。中心示例默认启用原生 TLS，若只用 WSS，删除中心 `[federation.tls]` 并切换边缘的 `center_url`。把两端和客户端的 `your-responses-model` 替换为同一原生 Responses 模型名。

1. 两端设置相同的 `EDGE_TUNNEL_TOKEN` 和 `EDGE_FEDERATION_TOKEN`，两个值必须不同。中心设置 `RESTAI_API_KEY`，边缘设置自己的 `EDGE_API_KEY` 和供应商 `OPENAI_API_KEY`。启用 Access 或 Portal 时还需为共享方配置 `service_key_env`。
2. 中心 `openai-responses-ws` 路由使用 `upstream_url = "peer:edge"`。边缘仅通过 `share_responses_ws_model` 允许该调用方使用本地固定的 `/v1/responses` WS 路由。模型必须通过中心的导入过滤。无需共享 Chat 模型，`share_models = "all"` 也不会授予 WS 权限。每次打开会话时由边缘校验权限，撤销共享并重载会关闭对应会话。
3. 启动两端后，在 Codex 配置中启用 WebSocket。在中心同机可使用下列地址。远程访问时请改用支持 WebSocket Upgrade 的 HTTPS 业务入口。

```toml
model_provider = "restai"
model = "your-responses-model"

[model_providers.restai]
name = "RestAI"
base_url = "http://127.0.0.1:8080/v1"
env_key = "RESTAI_API_KEY"
wire_api = "responses"
supports_websockets = true
```

每个客户端连接占用一个 HTTP/2 CONNECT 流，并绑定一个边缘上游 WebSocket。内部 CONNECT 只接受固定服务标识。客户端凭据留在中心，供应商密钥留在边缘。支持同连接内通过 `previous_response_id` 续接已完成的响应，跨节点会话强制 `store=false`。断线不会迁移会话或重放已派发请求。两端分别执行原有 WebSocket 限额、过滤与计量策略。预付模式仍受已有工具类型、消息字段及会话预算限制。

默认与 Chat 共用数据通道。混合流量下可在中心 `[federation.peers.reverse]` 设置 `websocket_connections = 1`，将最后一条数据连接专用于 WS。数量必须小于 `data_connections`，两端设置相同的数据连接总数。专用通道满载或离线时新会话返回 503，不挤占 Chat 容量。全局连接数与并发限制仍然生效。

这条固定模型 WS 路由不提供 HTTP Responses 回退、BYOK、跨节点二次导出或 Chat 模型转换。上面的 Codex + Qwen HTTP 示例仍需关闭 WebSocket。

```sh
cargo test --locked -p restai --test federation --test websocket
# 可选，要求 PATH 中有 codex。使用临时配置和本地模拟上游。
cargo test --locked -p restai --test federation codex_cli_loopback -- --ignored
```

### 边缘通过 HTTP 或 SOCKS5 代理连接中心

Windows 上启动本地代理后，在边缘现有的 `[federation.reverse]` 中加一行 `proxy_url`，填代理客户端实际监听的地址和端口。这个配置无需开启 TUN 或 Windows 系统代理。

```toml
proxy_url = "http://127.0.0.1:7890"  # HTTP CONNECT
# proxy_url = "socks5://127.0.0.1:1080"  # SOCKS5，中心域名由代理解析
```

代理要求认证时，在同一节填写 `proxy_username` 和 `proxy_password_env`，并在启动 `restai.exe` 前设置密码环境变量。HTTP CONNECT 使用 Basic 认证，SOCKS5 使用用户名和密码认证。

```toml
proxy_username = "edge-user"
proxy_password_env = "RESTAI_EDGE_PROXY_PASSWORD"
```

`proxy_url` 作用于边缘发起的全部隧道连接，包括控制连接和数据连接。中心的 TLS 或 WSS 地址和证书校验仍以 `center_url` 为准。代理不可用时，隧道继续通过已配置的代理重试。省略 `proxy_url` 时直连中心。

## 简化配置：多 Provider、多模型与模型列表

Provider 只定义一次上游地址、协议和 Key，入口通过 `models` 引用：

```toml
[[providers]]
name = "provider"
upstream_protocol = "anthropic"
upstream_url = "https://api.anthropic.com/v1/messages"
api_key_env = "ANTHROPIC_API_KEY"

[[routes]]
path = "/v1/chat/completions"
client_protocol = "openai"
models = ["provider/modela", "provider/modelb"]
```

客户端发送 `model = "provider/modela"`，网关选中该 Provider，并向上游发送实际模型 `modela`。模型名仅为占位示例；多个 Provider 可以同时出现在同一入口的列表中。Gemini 使用 URL 路径中的 `{model}` 占位符。旧固定上游和 `routing` 高级配置保持兼容。

`GET /v1/models` 返回去重、排序后的公开模型列表，复用网关认证并按路由/模型权限过滤，不请求供应商模型目录或消耗推理额度。CLI 与 embed 共用，支持配置重载；无固定模型的旧透传入口不会自动生成模型目录。

多 Provider 示例见 [providers.toml](src/core/examples/providers.toml)。

不同网关可以按对端独立导入和共享模型，支持按供应商选择和自动同步。

### 同一模型优先用内网 GPU，满载时用云端

在已有 `cloud` Provider、导入节点 `gpu-1` 和 OpenAI Chat 入口上追加下面的模型组。部署里的 `model` 填上游原始 ID。直连和反向隧道共用同一种引用写法。

```toml
[[routing.deployments]]
id = "lab-qwen"
provider = "peer:gpu-1"
model = "qwen"

[[routing.deployments]]
id = "cloud-qwen"
provider = "cloud"
model = "qwen"

[[routing.models]]
path = "/v1/chat/completions"
model = "qwen"
deployments = ["lab-qwen", "cloud-qwen"]
strategy = "priority"
```

调用 `qwen` 时，只有已授权且目录有效的远程部署参与调度。准入时隧道已满或节点离线，可选择已授权的云端。**请先确认允许把请求发往云端。** 请求派发后，即使收到 429 或 SSE 中断，也不会自动重放。还可使用 `weighted` 和 `least_inflight`。

原有 `cloud/qwen` 和导入别名仍可独立调用。若只希望公开组名，在 peer 上设置 `expose_imports = false`，并将此入口的 `models` 换成 `routing_only = true`。详见[完整中心配置](src/core/examples/provider-federation.toml)及[配置限制、权限与回滚](docs/provider-federation.md)。

## Count Tokens 与开源模型 Tokenizer

已支持 Anthropic `/v1/messages/count_tokens`、Gemini `:countTokens`、OpenAI Responses `/v1/responses/input_tokens`，并提供 Chat Completions / Interactions 的网关计数扩展入口。复用模型路由和访问权限，不通过执行生成来模拟计数。

开源模型可通过 `[[token_counting.tokenizers]]` 绑定本地 Hugging Face `tokenizer.json` 和实际 chat template，支持 BPE / WordPiece / Unigram 等分词器。CLI 与 Embed 均需显式启用 `local-tokenizers` feature（CLI 构建使用 `cargo build --locked --release --features local-tokenizers`）；默认构建保留上游计数 API，不编入本地分词与模板引擎。缺少模板或遇到不支持的输入时明确拒绝，不以字符比例冒充准确计数。

本地 tokenizer 示例见 [count-tokens.toml](src/core/examples/count-tokens.toml)。

## 默认配置与显式重载

不传 `-c` / `--config` 时，启动、校验和重载均使用**当前工作目录**中的 `restai.toml`，不搜索可执行文件目录或系统目录。修改文件不会自动重载，需显式执行命令：

```sh
cargo build --locked --release
# 终端一：按默认路径启动，真实上游密钥需先 export
./target/release/restai
# 终端二：在相同工作目录修改 restai.toml 后
./target/release/restai -t
./target/release/restai -s reload
```

指定其他配置时，启动与重载须选择同一文件；可以使用绝对路径在其他工作目录发起重载：

```sh
./target/release/restai -c /absolute/path/gateway.toml
./target/release/restai -c /absolute/path/gateway.toml -s reload
```

`--signal reload` 等价于 `-s reload`。命令等待运行实例的确认：成功输出 `configuration reloaded` 并返回 0；解析、密钥、协议或 JS 校验失败返回非零，**旧配置继续服务**。`--check` / `-t` 仅校验，不重载、不要求 API 密钥；与 `-s reload` 互斥。重载端由运行进程重新读取自己的配置路径，不接受客户端指定任意新配置。

| 配置项 | 重载行为 |
| --- | --- |
| 路由、协议、上游地址、模型、stream、filters | 后续请求使用新快照；已有 keep-alive 连接的下一请求也生效 |
| 网关/上游密钥环境变量名、JS 源码和权限 | 重新读取**服务进程**的环境并重新安装脚本；控制命令不需要上游密钥 |
| 请求/响应/事件大小、请求级超时、上游连接超时、缓冲池参数 | 后续请求使用新配置，已开始的请求/SSE 保持旧配置 |
| `header_timeout_secs`、`downstream_write_timeout_secs` | 仅新连接生效，已有连接保留原 transport 配置 |
| `upstream_ca_file`、`upstream_pool_shards`、`upstream_pool_max_shards`、`upstream_pool_target_requests`、`upstream_max_connecting` | 后续请求使用新 transport；兼容时保留所有分片，旧 SSE 继续使用旧池 |
| `shutdown_timeout_secs` | 后续退出时使用当前配置 |
| `listen`、`workers`、`max_connections`、`max_inflight` | 暂不支持在线修改；整个重载被拒绝，需重启 |

其他终端新执行的 `export` 不会修改已有服务进程的环境；如果新密钥变量不在服务环境中，需要重启注入。

全部 worker 的快照在准备成功后一次性发布；新增 deployment/共享 quota 的限流状态仅在发布前提交，失败候选不会固定从未生效的 ID/策略，已生效状态的债务仍跨删除/重新添加保留。旧 SSE 不会因重载被终止，且仍占用原有的全局连接/在途请求额度。旧 JS 的 VM/文件授权随正在使用它们的请求保留，直到结束；重载不是立刻撤销已有请求权限的操作。脚本 VM 数量限制是每个已安装脚本代际的上限，连续重载且旧长流未结束时，新旧代际资源会叠加。Rust 原生插件仍需编译注册，`runtime::run` / `run_until` 的旧 SDK 行为不变；文件驱动的嵌入式启动可用 `runtime::run_config`。

控制通道是带 256-bit 随机令牌的 loopback TCP，不依赖 Unix 信号，因此命令也适用于 Windows（`restai.exe -s reload`）。配置旁生成 `<配置文件名>.control.json`，记录 PID、本地地址和令牌；**配置目录必须可写且仅向可信用户开放**，不要提交、共享或手动编辑该文件。Unix 文件权限为 0600，Windows 继承目录 ACL；必须通过目录权限保护令牌。正常退出自动删除。强杀、崩溃或掉电可能残留文件，程序不会自动抢占：核实原实例已退出后才可删除残留并重新启动。配置路径的目录会规范化，但配置文件本身的符号链接别名不合并，应始终使用同一路径。

控制请求串行处理并有读写超时及消息上限。命令等待确认最多 120 秒；超时或确认连接中断时，重载结果可能不确定，应查看服务日志，不能据此断言已经回滚。不支持 `kill -HUP`、自动文件监视或监听 socket/worker 代际切换。

## 已实现

| 领域 | 实现 |
| --- | --- |
| 事件模型 | 每个 OS worker 独立 Tokio current-thread runtime；Linux 由 Mio 使用 epoll，macOS/BSD 为 kqueue，Windows 为 IOCP；共享非阻塞监听 socket |
| 请求状态机 | Accepted → Reading → Routing → Connecting → Headers → Streaming → Completed；Failed/Cancelled 为终态 |
| 内存/缓冲 | 请求级 RAII；有界可回收 BytesMut 池；只在唯一所有权时回收；大缓冲不长期缓存；不可变 Bytes 链 |
| SSE | 增量 UTF-8、BOM、LF/CRLF/CR、多行 data、comment、event/id/retry、事件大小上限、截断/终止校验 |
| 流式转发 | pull-based 背压，无无界 channel；下游断开释放 reqwest 上游；转换模式有心跳；原始直通字节保真，不注入可能破坏半事件的心跳 |
| 超时与容量 | 全局连接/独立读体/执行信号量、按路由与上游 origin 配额、全局编码 body 字节预算、客户端请求头和读体超时、独立下游写阻塞超时、优雅退出 |
| 转换 | 三协议双向请求、普通响应、SSE 文本/工具调用/finish/usage；并行工具参数隔离；Gemini 工具参数有界聚合；Anthropic 多工具输出顺序化 |
| 插件 | Rust/JS 自定义协议；Module/Filter 请求、响应、SSE、on_billing；JS 可 await 受限 fetch |
| 配置重载 | 默认 restai.toml；`-s reload` 显式重载、失败保留旧配置、已有 SSE 保留旧快照 |

**零拷贝的准确范围**：同协议 SSE 转发直接移动/共享上游 `Bytes`；单事件 SSE 编码使用 payload slice 和 buffer chain；转换/过滤后的同批已就绪小事件可复制一次合并为至多 64 KiB 的连续 HTTP frame，以减少逐事件 framing。单个大事件保留共享切片，不等待未来 token 凑批次。这是用户态减少复制，不是 Linux `splice`/`sendfile` 内核零拷贝。跨协议 JSON 转换必然需要解析和重新编码；TLS 同样不宣称内核零拷贝。

### 推理执行时间

普通 HTTP 模型推理会等待上游返回响应头、完整 JSON 响应体或 SSE 流。网关不再因推理耗时、流式空闲或累计时长中断请求。断开连接、显式取消与上游错误仍会结束请求，并发、内存、认证与计费约束继续生效。

客户端请求体读取、限流重试窗口及 WebSocket 等其他操作仍使用各自的超时设置。

## 上游性能与资源隔离

- CLI 日志使用独立线程和有界丢弃队列（1024 条、每条最多 16 KiB）。stdout 堵塞不会阻塞网络 worker；队列满时丢日志而非反压请求，输出恢复后报告累计丢弃/截断数。正常退出最多等待 100 ms 尝试刷新，不能保证崩溃或堵塞时日志完整。SDK 自行安装 tracing subscriber 时需自行选择非阻塞 writer。
- `max_reading`（默认 256）独立限制请求体读取，读体阶段按路由均分额度；完整读入后再获取 `max_inflight` 执行名额。执行名额默认在路由和上游 origin 之间共享，不会因为空闲路由预占而拒绝热门路由。需要隔离时，用 `max_route_inflight` / `max_upstream_inflight` 显式设置单路由/单 origin 上限。总额度始终生效，超额立即 503，没有无界等待队列。
- `max_buffered_body_bytes` 默认 128 MiB，跨 worker/重载代际共享；读入前逐块预留请求和非流式响应 payload 的字节数，普通响应持有预算直到输出消费/取消。它不是总 RSS 上限，不包括 JSON DOM、转换瞬时副本、BytesMut 额外容量、SSE 状态、缓存 slab 或 TLS/HTTP 缓冲；原生插件仍为可信代码。
- 无 JSON hook 的内置跨协议 JSON 转换达到 `json_offload_threshold_bytes`（默认 64 KiB）后移出网络 reactor。全局最多 `clamp(workers, 1, 16)` 个转换任务执行，等待受执行名额限制；取消时后台任务仍持有自己的字节预算和 CPU 名额直到完成。原始 scanner、小包、原生插件 hook 与 SSE 转换仍在原有路径执行。
- HTTPS 默认每 worker 一个连接池。上游允许多个物理连接且 HTTP/2 流名额成为瓶颈时，可显式设置 `upstream_pool_shards = 4`（范围 1..=16，默认 1）。这是增加物理连接/独立流名额，不是降低协议校验成本；低并发、小请求未必更快，也不能绕过服务商连接/账户配额。普通 HTTP 请求仍只选第一个池。
- 可选 `upstream_pool_max_shards = 16` 开启按 origin 在途负载的 HTTPS 自适应池：worker 内优先选择较空闲的池，达到 `upstream_pool_target_requests`（默认 100）后扩池，不超过显式上限。默认关闭，普通 HTTP 不启用；占用持续到上游 body/尾部 drain 结束。这是池数量预算，不是物理连接硬上限，也不跨 worker 搬运连接。
- `upstream_max_connecting` 默认 16（范围 1..=256），限制每 worker 的同一代池中所有 origin/分片共享的新连接建立并发，涵盖 TCP/TLS。排队期间仍占用请求准入名额。建连完成或取消时释放建连名额。它不限制已建立的总连接数，跨 worker/不兼容重载代际会叠加。
- 私有 HTTPS 上游可设置 `upstream_ca_file = "certs/upstream-ca.pem"`；额外信任 PEM CA，不替换公共根，不关闭证书/主机名验证。CLI 相对路径以配置文件目录为基准；嵌入式 `GatewayConfig` 路径由宿主解析。CA 只在准备/重载时读取，不在每请求热路径读文件。
- HTTP/1.1 / HTTP/2 错误体和转换 SSE 的协议终止后尾部有界 drain，默认最多 200 ms / 64 KiB，全局最多 `min(max_inflight, 32)` 个任务，无排队；超限或任务满直接关闭。不会延迟错误响应或 `[DONE]`，不会重试请求；紧随其后的请求仍可能因旧连接尚在 drain 而新建连接。HTTP/2 先只轮询至多 8 次已就绪尾帧（不等待），必要时使用相同异步 drain 名额，减少不必要的 CANCEL；后台另有 1024 帧上限，防止零字节尾帧空转。下游取消、流错误不启动尾部回收。
- reload 保留各 worker 的所有上游连接池（连接超时、CA 文件内容、分片数、自适应上限/目标及建连上限均未变时）及缓冲池（尺寸/缓存数未变时）。路由/密钥/模型变化不再无条件清空连接池；上述 transport 设置变化则创建新池；CA 支持相同路径的内容轮换。连接、读体、执行和 body 字节预算跨代际共享；前述全局预算值与 listen/workers 一样，修改需要重启。路由/origin 配额可重载，但既有请求保持其原快照和计数，不被强行抢占。

同协议、无需转换、响应 hook 或同步计量的普通响应直接共享 Bytes 转发，不整包缓冲。已知长度会保留 Content-Length；未知长度在转发前逐块检查 `max_response_bytes`，读取失败、截断或超限在响应头已发送后通过传输错误关闭。转换、响应/计费 hook 或需要整包计量的响应仍完整读取。

请求仍先完整校验后再发送上游；普通 JSON 转换/response hook 仍需完整响应。没有为降低延迟而提前转发未经校验的计费请求，也没有承诺全路径零拷贝或总 RSS 硬隔离。

## Access / Error 日志

新增独立的 `[logging.access]` 与 `[logging.error]`：支持 JSONL/文本、大小/时间轮换、历史保留，以及文件、stdout/stderr、syslog UDP 多目标输出。共享有界后台写入线程，不让磁盘或 collector 拖住网络 worker；默认关闭且不依赖 `[observability]`。配置示例见 [restai.toml](restai.toml)。

## 模型路由、观测与统一计量

**分层调度与流量插件**。显式模型路由可引用 `selector = "restai.tiered_v1"` 的命名策略。按配置顺序尝试各层，同层支持加权无放回排序或加权最少在途。Rust 和隔离的 QuickJS 插件可按授权调整顺序、排除部署、停流或限制重试。旧配置默认不启用。详见[配置和运行边界](docs/routing-scheduler.md)、[插件接口](docs/routing-plugins.md)、[本地灰度配置](src/core/examples/tiered-routing.toml)和[示例脚本](src/core/examples/traffic-canary.js)。

```sh
cargo run --locked -- --config src/core/examples/tiered-routing.toml --check
cargo test --locked -p restai-embed --features protocol-openai,javascript --test tiered
```

新增可选的 API Key + model 渠道绑定：实例级严格 LRU、每请求更新时间、SQLite 持久化、手动渠道及可插拔选择策略。示例为 `src/core/examples/routing-bindings.toml`。

新增编译式 model/deployment 路由、供应商账户共享并发/RPM/TPM、熔断/半开与发送前 fallback；固定维度指标、W3C trace、独立鉴权 metrics、readiness、有界异步报告；三协议文本/函数工具可信计量及无预付费独立 TPM。默认固定上游与关闭观测的路径保留。

可运行示例为 `src/core/examples/gateway.toml`。未知模型不落到隐藏默认上游；已发送的推理请求默认不重放，显式限流重试规则见上文。

## 协议覆盖审计

原生透传、可转换字段、供应商用量、供应商成本估算和网关租户扣款是不同能力。原生可用不意味着可做跨协议转换或预付费。

| 协议族 | 已接入 / 本轮修复 | 尚未覆盖 |
| --- | --- | --- |
| Clairic / Clairic Flash、TypeSafe System One | 原生结构化请求和回答、共享密钥/BYOK 成本报告。固定模型有可信整单上限时，可显式启用本机预付或 Portal v3 按输入扣款 | 无可信上限的请求、Jev ↔ Clairic 转换 |
| OpenAI / Cohere / DashScope Embeddings | 文本用量观测、成本估算和固定模型单文本的本机分项扣款。Cohere 读取 `meta.billed_units.input_tokens`，图片单位独立处理 | 混合媒体计价和批处理协议未覆盖；不同任务类型、批量约束、向量编码不能通用转换 |
| Cohere / DashScope Rerank | 原生调用；DashScope 使用固定模型，Cohere → DashScope 仅转换审计过的文本输入 | 搜索单位、不同模型返回的 token 及多媒体单位没有统一扣费策略 |
| OpenAI Chat / Responses、Anthropic Messages、Gemini GenerateContent / Interactions | 原生 JSON/SSE 与受限跨协议转换，部分文本模式可付费 | Interactions 没有有界文本扣费证明；状态资源、厂商工具及专属参数不能普遍跨协议转换 |
| 图像、HTTP/WS 语音、视频、实时协议 | 原生及若干转换组合；按请求或按模态使用显式计量配置 | 并非所有格式、异步资源、实时回合或上游 usage 都能结算；无对应计量证据时不按零费处理 |

## 支持范围与限制

- 跨协议支持：文本/system、函数工具定义/调用/结果、token limit、temperature/top_p、stop、tool_choice、流结束、基本 usage。仅一个 choice/candidate。
- Anthropic 目标要求显式 `max_tokens`，不会偷偷设置可能扩大费用的默认值。Anthropic cached input token 纳入输入 token 总数；厂商特有的缓存/推理/计费细分信息不是无损映射。
- 图像和音频支持部分转换组合。聊天请求的可选设置可能降级，例如非 OpenAI 目标会省略逐 token 概率。跨协议无法恢复的会话、权限要求和不可表示的媒体仍会报错。
- 同协议且无请求 JSON hook 时，只扫描路由字段并保留请求原字节；别名/stream 改写使用 Bytes 切片。未知 JSON 字段和原始 SSE 可透传，但不是完整 HTTP 任意头透明代理。不自动转发 Anthropic beta 等扩展头。
- Gemini 客户端路由使用固定 `/v1beta/models/<model>:generateContent` / `:streamGenerateContent`，流选择来自路由 URL 或配置 `stream`，而非请求体。
- JSON 上游成功响应归一化为 200；错误流开始后不能更改 HTTP 状态。转换模式发送 SSE `event: error`；字节直通模式使用传输错误关闭，不伪造 `[DONE]`。
- 内置 worker 是线程而非 fork 进程；尚无监听地址/worker 热切换、动态 `.so`/WASM、下游 HTTP/2/TLS、跨节点配额、内置 OTLP 后台或完整管理控制面。
- SSE EOF/终止校验只在解析/转换模式启用；原始直通路径不解释供应商事件语义。

### 请求级 BYOK

支持客户端每次请求携带自己的**上游服务商 API Key**，网关完成协议转换、JSON/SSE 用量采集与配置价格下的费用估算记录，不代扣平台余额。默认关闭，按路由显式启用；用户 Key 不存入共享配置或记录。配置示例为 `src/core/examples/byok.toml`；OpenRouter 示例见 `src/core/examples/openrouter-byok.toml` 和 `src/core/examples/openrouter_byok.py`。

### 计费账本后端

支持本机独占账本、PostgreSQL 直连和 Portal HTTP 三种模式。原有配置保持有效。多网关共享余额且不依赖 Portal 时，启用 `postgres-ledger` 构建功能，使用[直连配置示例](src/core/examples/postgres-ledger.toml)和[部署及对账说明](docs/postgres-ledger.md)。直连使用独立账本与本机鉴权，切换现有账户前需要核对余额及未决冻结。

### 压缩、网页工具与图像任务

完整协议构建支持 Portal 通过 `openai-response-compact` 选择 [Responses 压缩](https://developers.openai.com/api/reference/resources/responses/methods/compact)，通过 `deepseek-search` 和 `deepseek-fetch` 接入 [DeepSeek Search / Fetch](https://api-docs.deepseek.com/guides/search/)。客户端 JSON 中的 `model` 指向 Portal 公开模型。转发压缩请求时替换为上游模型，转发网页工具时移除此选择字段。网页由上游服务读取，网关自身只连接渠道指定的地址。

图像任务采用 [Midjourney Proxy 的 JSON 操作](https://github.com/trueai-org/midjourney-proxy/blob/main/docs/manual/06-api-reference.md)。为每个操作配置一个独立的同名客户端和上游协议。`mj-imagine`、`mj-blend`、`mj-describe`、`mj-shorten`、`mj-edit`、`mj-retexture`、`mj-action`、`mj-modal` 和 `mj-video` 分别指向 `/mj/submit/<动作>`。`mj-tasks` 指向 `/mj/task/list-by-ids`，只接收 1 至 50 个明确指定的任务 ID。图像字段使用 PNG、JPEG 或 WebP 内联数据，JSON 最多 4 MiB，另受网关本身请求大小限制。禁用回调地址、任意选号和全库任务列表。使用按调用者凭据隔离任务的 Bearer 代理，避免多用户共用同一代理令牌。提交后用代理返回的任务 ID 查询状态，网关不代管任务归属或扣费。

上述新目录项只接受调用方自带上游凭据。配置见相邻 Portal 的 `deploy/local/gateway.multimodal.toml`，请为客户端 Key 开通所需入口和模型。

### 外部 Portal Key 与在线计费

现已支持同级 `restai-portal` 签发 API Key、充值并作为独立账务中心。网关按需验证热 Key，使用中心预授权额度、本地可信计价、独占 WAL 和批量幂等结算，不同步完整用户或 Key 表。配置示例为 `src/core/examples/portal.toml`。原本机账本模式继续保留，不与 Portal 同时扣款。

使用 `cargo build --locked -p restai --no-default-features --features protocols` 构建完整协议网关。`target/debug/restai --portal-contract` 输出动态目录方向、传输方式、计量方案和销售协议版本，供 Portal 的 `pnpm gateway:check` 验证。启用分组销售前先升级节点、确认目录回执并排空旧授权。每节点需要独立的 `node_id` 和持久化日志路径。

Portal 目录可将公开模型指向不同厂商模型。授权和扣费按公开模型执行，渠道凭证按健康和权重选择。分组销售开启时，网关在派发前取得跨节点许可，按本次确定的分组价格单独预留。额度按 UTC 分钟计，并发许可到期不会解冻资金。原生 OpenAI Live 和 Gemini Interactions 上游仅支持 BYOK。

同步操作新增文本向量、重排、传统补全、文本审核、Bedrock Converse 和 Vertex GenerateContent。云端请求选用固定模型地址和 Bearer 凭据。预付操作需要相应的多计量价格，重排的搜索单位和 Token 不互换。供应商用量缺失或冲突时保留待核对记录。不要把自带 Key 的地址或临时令牌放入请求 URL。

本机账本使用独占日志，适合单机部署。[原有价目](src/core/examples/access.toml)与[分项销售价](src/core/examples/billing-settlement.toml)共用计价内核和余额。迁移时保留日志路径，将目标模型从 `access.accounting.models` 移到 `access.accounting.tariffs`，同一模型仅允许一份扣款价。[只读试算](src/core/examples/billing-preview.toml)不会冻结或扣除余额。支持范围、流水核对和回滚步骤见[计费设计第 10.5 节](docs/billing-design.md#105-实际扣款与结算)。

[多模态预付示例](src/core/examples/billing-multimodal.toml)覆盖 Jev、Clairic、语音桥和异步视频。结构化决策每次只收一次输入费，原生语音 WS 与语音桥按任务结算，视频沿用建单时的价格。语音和视频迁移时删除对应旧单价，保留原来的任务上限和日志。各类终态必须提供的字段见[第 10.6 节](docs/billing-design.md#106-结构化决策与音视频分项扣款)。Portal 管理端发布 Jev、Clairic、DashScope 语音 token 和视频分项价格时，先迁移 Portal 并开启 `portal.durable_request`。协议、上限和流式异常处理见[第 10.7 节](docs/billing-design.md#107-portal-分项结算与流式证据)。

可选的[动态预留与批量授信](docs/billing-design.md#109-按请求预留批量授信与流式增额)支持按已验证的纯文本输入上限冻结额度。Portal v3 可一次申请多笔独立授权。流式增额需要上游支持暂停协议，普通 SSE 继续预留完整输出上限。

流式中断、用量冲突和异步超时会保留冻结。启用[UNKNOWN 自动对账](docs/billing-design.md#108-unknown-自动对账与解冻)后，账本用可信逐请求回执按原价补扣或解冻。Portal 按供应商启用，本机可配置只读回执文件。

## Server Tools：直接接入 HTTP MCP

用户可将自己的 **HTTP MCP 服务**注册到 `server_tools`，网关自动发现允许的工具、注入模型函数定义、执行 `tools/call` 并多轮续接。支持 MCP `2026-07-28` / `2025-11-25`、JSON/SSE 工具响应、路由/profile/租户 allowlist、逐轮费用结算、取消及原子重载。普通 SDK 可通过路由默认 profile 使用，无需自行执行工具。

配置示例：[src/core/examples/server_tools.toml](src/core/examples/server_tools.toml)。仅调用管理员预授权的只读工具。文本、图片、音频、内联资源和资源链接按有大小限制的 JSON 返回模型，网关不会打开资源链接。下游 SSE 在最终回答完成后输出。不支持 stdio、任意 REST/JS 执行器或自动批准写操作。

## JavaScript / Rust 自定义协议与计费

- Rust 内置标准协议；用户私有协议可通过 JS `protocol` 对象或 Rust `ProtocolAdapter` 维护。
- 默认构建启用 QuickJS；`cargo build --no-default-features --features protocols` 可生成保留三协议、不含 JS 的原生版本。
- JS `fetch` 是受 origin 白名单、次数/并发/体积/超时约束的异步网络接口，默认禁网。
- 内置 njs 风格 Buffer、crypto/WebCrypto、TextEncoder/Decoder、querystring、zlib、只读 XML，以及显式授权的异步 fs / process.env 子集。示例：`src/core/examples/standard_library.toml`。
- `on_billing` 读取转换前的上游数据，合并累计 token/cache/金额快照；不是自动扣费或 exactly-once 结算。
- 完整 JS 示例：`src/core/examples/javascript.toml` + `src/core/examples/custom_protocol.js`，可对接本地 mock 的 `/custom`；Rust 例子：`src/core/examples/custom_protocol.rs`。

Rust 宿主 JSON/协议 API 支持局部 SIMD 提取、原文替换、三协议 JSON/SSE 编解码和流式 `state.append`；示例为 `src/core/examples/host_protocol.toml`。

JS 默认在有界专用 executor 执行，支持显式 inline 低延迟模式；可信进程内 bytecode cache、标准库惰性加载、VM-local 增量计量 state、QuickJS 原生惰性输入属性、直接对象桥接、批量 SSE 和计费订阅已实现。每会话仍有独立 runtime/context；没有可变 VM 池或无条件零开销承诺；脚本修改需显式执行配置重载。

## 验证与基准

```sh
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked --all-targets
cargo run --locked -- --config restai.toml --check
cargo build --locked --bins --examples
python3 .github/ci/smoke.py
cargo run --locked --release --example codec_bench -- 1000000
```

测试包含真实本地 HTTP 上游：增量转发、终止后及时回收、半事件透明转发、超限、截断、脱敏、取消/并发名额释放、插件生命周期，以及三协议转换矩阵。不会调用外部模型。请在目标系统上验证平台专属行为，包括 Windows IOCP 和 Linux epoll。

microbenchmark 仅测 SSE codec，不代表代理并发吞吐、尾延迟、TLS 或与 NGINX 的对比结论。

## JSON 极限优化路径

已实现按需扫描、SIMD 字节搜索与 UTF-8 校验、simd-json 借用 tape、worker scratch 复用、零 DOM 别名切片改写，以及 SSE 借用式融合编解码与固定前缀缓存。保留公开 `serde_json::Value` 仅用于插件兼容和需要持有的子树；核心 JSON 解码不再使用 serde_json。

本地 JSON 性能和分配基准：

```sh
cargo run --locked --release --example json_bench -- 300000
cargo run --locked --release --example json_allocations
```

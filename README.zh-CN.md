# restai

<p align="center">
  <a href="README.md">English</a> | <strong>简体中文</strong>
</p>

<p align="center">
  <a href="LICENSE"><img src="https://img.shields.io/badge/License-MIT-blue.svg" alt="License: MIT" /></a>
  <img src="https://img.shields.io/badge/Rust-1.88%2B-orange.svg" alt="Rust 1.88+" />
  <img src="https://img.shields.io/badge/unsafe-forbid%20(core%20Rust)-brightgreen.svg" alt="forbid unsafe_code" />
</p>

使用 Rust 实现的 **SSE-native AI Gateway**。借鉴 NGINX 的 worker/event loop、显式状态机、请求生命周期和 buffer chain/filter chain，内置 OpenAI Chat Completions / Responses、Anthropic Messages、Gemini GenerateContent / Interactions 的常用协议转换，并支持原生 WebSocket/实时模型、语音、图像、视频、向量、重排和结构化决策端点。

`restai` 是可运行、可测试的实现，但不是 NGINX 的完整替代品，也不宣称已达到其性能或生产成熟度。业务 Rust 代码保持 `#![forbid(unsafe_code)]`；可选 QuickJS 引擎的 vendored C/FFI 补丁含底层 `unsafe`，详见 [vendor/README.md](vendor/README.md)。

---

## 目录

- [架构与目录结构](#架构与目录结构)
- [快速开始](#快速开始)
- [支持的协议与端点](#支持的协议与端点)
- [路由、多 Provider 与联邦](#路由多-provider-与联邦)
- [Token 计数、计费、BYOK 与 Portal](#token-计数计费byok-与-portal)
- [扩展能力：Server Tools（MCP）与插件](#扩展能力server-toolsmcp与插件)
- [运维、热重载与可观测性](#运维热重载与可观测性)
- [引擎架构、性能与边界](#引擎架构性能与边界)
- [验证与基准测试](#验证与基准测试)
- [开源协议](#开源协议)

---

## 架构与目录结构

### 共享内核与三个入口

- `src/kernel`：唯一无传输依赖的协议、JSON/SSE 编解码、计费/估价与客户端 `Session` 状态机实现，可独立编译为 WASM。详见 [内核说明](src/kernel/README.md)。
- `src/gateway_runtime`：CLI 与 Embed 共用的唯一原生请求执行引擎、插件 SDK、资源预算与宿主控制。详见 [运行时说明](src/gateway_runtime/README.md)。
- `src/core`：独立 CLI/服务的监听、worker、进程信号与控制通道入口，并保留原 `restai::*` SDK 导出路径。
- `src/embed`：进程内宿主网关嵌入与框架挂载（Tower / Axum），与 CLI 共用执行引擎，不维护独立编排或用量提取。详见 [网关 Embed 说明](src/embed/README.md)。
- `src/client_embed`：客户端 Rust、WASM/JS 与 C ABI FFI 入口，不依赖原生网关运行时。详见 [客户端 SDK 说明](src/client_embed/README.md)。

```text
.
├── Cargo.toml           # Cargo workspace 与共享发布配置
├── Cargo.lock           # workspace 共用依赖锁文件
├── src/
│   ├── kernel/          # 可移植协议、JSON/SSE、计费和客户端状态机
│   ├── gateway_runtime/ # CLI 与 Embed 共用的原生请求执行和插件宿主
│   ├── core/            # 独立 CLI、监听器和兼容 SDK 门面
│   ├── embed/           # 网关嵌入式入口（Tower / Axum）
│   └── client_embed/    # 客户端 Rust/WASM 及 ffi/ C ABI 入口
├── docs/                # 设计文档、协议审计与性能基准报告
├── .github/             # CI、发布工作流及验证脚本
└── restai.toml          # 默认运行配置
```

`src/core` 是默认 workspace 成员（crate 与二进制名称仍为 `restai`）。下文命令均在仓库根目录执行，构建产物位于根目录 `target/`，也可通过 `cargo ... --manifest-path src/core/Cargo.toml` 显式指定核心 crate。

### 协议模块按需编译与 Feature 开关

内置协议位于 `src/kernel/src/protocol/`，是以 **Cargo feature** 控制的静态 Rust 模块（非运行时 `.so` 插件）。共享层只提供 canonical 类型、SIMD JSON、SSE framing 与借用输出支持，不会在每个 token 上切换多套协议分支。

默认启用 `protocols`（`protocol-openai`、`protocol-anthropic`、`protocol-gemini`、`protocol-typesafe`、`protocol-cloudflare`）和 `javascript`。可选 feature 包括 `local-tokenizers`、`otel` 与 `postgres-ledger`。

```sh
# 仅 OpenAI，不包含其他协议或 JavaScript
cargo build --locked --release --no-default-features --features protocol-openai

# 仅 OpenAI + Anthropic，支持双向转换
cargo build --locked --release --no-default-features --features protocol-openai,protocol-anthropic

# 全部内置协议的原生版本，不包含 JavaScript
cargo build --locked --release --no-default-features --features protocols

# Gemini + JavaScript（宿主标准协议 API 也仅暴露已编译的 Gemini）
cargo build --locked --release --no-default-features --features protocol-gemini,javascript

# 纯核心：由嵌入式宿主自行注册自定义 Rust 协议
cargo build --locked --release --no-default-features
```

> **关于 `--no-default-features`：** 关闭默认 features 会同时移除 JavaScript 和所有内置协议。如需保留内置协议但移除 JS，请使用 `--no-default-features --features protocols`。未编译的内置协议不会被注册，配置或 JS 引用时会明确报错。

在 Rust SDK 中也可按需只注册部分已编译适配器：

```rust
use restai::{plugin::Registry, protocol::openai};
use std::sync::Arc;

let mut registry = Registry::default();
registry.register_adapter(Arc::new(openai::Adapter)).expect("unique adapter");
// 将 `registry` 传给 Gateway::new / runtime::run_until。
```

依赖写法示例：`restai = { path = "src/core", default-features = false, features = ["protocol-openai"] }`。Cargo features 在依赖图中是可加的，`Registry::builtins()` 只安装当前编译启用的模块。静态模块不是安全隔离边界。

---

## 快速开始

需要 **Rust 1.88+**（建议使用当前 stable；仓库已包含 `Cargo.lock`）。

### 1. 本地演示（无需真实 API 密钥）

```sh
# 终端一：启动本地 Anthropic mock 上游
cargo run --locked --example mock_upstream

# 终端二：启动双 worker 网关
cargo run --locked -- --config src/core/examples/local.toml

# 终端三：发送 OpenAI 格式流式请求，由网关转换为 Anthropic Messages
curl -N http://127.0.0.1:8080/v1/chat/completions \
  -H 'Content-Type: application/json' \
  -d '{"model":"local-alias","messages":[{"role":"user","content":"hello"}],"max_tokens":128,"stream":true,"stream_options":{"include_usage":true}}'
```

去掉 `"stream": true` 可验证非流式 JSON 转换。`GET /healthz` 提供进程存活检查，不探测上游连通性。

### 2. 接入真实上游

请先将配置中的模型名改为你账户实际可用的模型（示例模型名仅作占位，不保证可用性）。

```sh
cargo run --locked -- --check
export ANTHROPIC_API_KEY='你的密钥'
cargo run --locked --release
```

常用起始配置：
- [`restai.toml`](restai.toml)：OpenAI 客户端 → Anthropic，同时提供原生 `/v1/messages` 入口，两者公开模型名为 `anthropic/claude-sonnet-5-6`。
- [`src/core/examples/openai.toml`](src/core/examples/openai.toml)：Anthropic 客户端 → OpenAI。
- [`src/core/examples/gemini.toml`](src/core/examples/gemini.toml)：OpenAI 客户端 → Gemini（自动切换 `:generateContent` / `:streamGenerateContent?alt=sse`；Gemini 模型由 URL 决定，不设置 `upstream_model`）。

安全与传输默认策略：
- `--check` 校验语法、协议、路由与资源预算，不要求密钥环境变量存在；实际启动时会校验。
- **默认仅监听 loopback。** 非 loopback 监听**必须**配置 `access` 或 `gateway_api_key_env = "RESTAI_API_KEY"`，否则 `--check`、启动与重载均失败关闭。旧单密钥客户端发送 `Authorization: Bearer ...`。下游 HTTPS 建议由 NGINX、Caddy 或负载均衡器终止。
- 仅当可信反向代理已完成鉴权且后端端口不对不可信网络开放时，才显式设置 `allow_unauthenticated = true`（默认 `false`，仅适用于独立监听器，不会关闭已配置的网关认证）。
- `upstream_url` 必须是完整固定 API endpoint。默认上游密钥从环境变量读取，绝不转发客户端的 `Authorization`、`Cookie` 或任意请求头；BYOK 路由仅提取指定凭据并按目标上游协议重建认证头；禁用重定向与环境代理。
- 上游 4xx/5xx 保留 HTTP 状态码与 `Retry-After`，最多读取 16 KiB / 200 ms 提取 `error.message`、字符串 `error` 或 `message`，遮蔽已知凭据并截断长度后输出客户端协议错误体，不透传原始 HTML/metadata，也不盲目重试计费请求。

### 3. Windows 说明

PowerShell 中可直接运行上述 `cargo run` 命令，编译产物为 `restai.exe`。请使用 `curl.exe` 而非旧版 PowerShell 的 `curl` 别名，且不要使用 Bash 的 `\` 续行符。

```powershell
cargo build --locked --bins --examples
python -m unittest discover -s .github/ci -p "test_*.py"
python .github/ci/smoke.py
# PowerShell 设置上游密钥：
$env:ANTHROPIC_API_KEY = '你的密钥'
```

Windows 已禁用监听端口 `SO_REUSEADDR`，并注册 Ctrl-C / Ctrl-Break / 控制台关闭事件以优雅排空活跃 SSE（smoke 测试通过独立进程组发送 Ctrl-Break 验证）。服务宿主可通过 `runtime::run_until` 接入自定义停止通知；当前二进制不是原生 Windows SCM 服务。

### 4. 预构建发布包

发布时在 `main` 分支手动触发 `gh workflow run release.yml --ref main -f version=0.2.0`（见 [release.yml](.github/workflows/release.yml)）。每个版本提供经校验的 **Linux / macOS / Windows（x64 与 ARM64）** CLI、网关 Rust Embed、客户端 C ABI 动态/静态库、baseline 与 SIMD WASM/JS 包以及 Cargo source SDK，并附带构建来源信息与 SHA256 校验和。常规 Rust/Cargo 集成请优先使用 Cargo source SDK（预构建 Rust Embed 与编译器版本绑定，不提供稳定 C ABI）。

---

## 支持的协议与端点

### 协议矩阵

| 协议族 | 协议 / 端点 | 核心能力与示例 |
| --- | --- | --- |
| **对话与 Responses** | `openai`、`openai-responses`、`anthropic`、`gemini`、`gemini-interactions` | 原生 JSON/SSE 及无状态文本/函数工具双向转换。`gemini-interactions`（`protocol-gemini`）支持 `/interactions`、model/agent JSON、`step.*` SSE 与 `get`/`delete`/`cancel` 资源路由（[`gemini-interactions.toml`](src/core/examples/gemini-interactions.toml)）。 |
| **结构化决策** | `typesafe-systemone`（`protocol-typesafe`）、`cloudflare-clairic`（`protocol-cloudflare`） | 原生 typed JSON 决策端点，结果原样返回不伪装成聊天协议。TypeSafe 支持 JSON、图片 multipart、官方 opt-in 头、BYOK 与费用估算（[`typesafe.toml`](src/core/examples/typesafe.toml)）；Clairic 支持 `clairic` / `clairic-flash` 与内嵌图片/PDF（[`clairic.toml`](src/core/examples/clairic.toml)）。 |
| **实时与原生 WebSocket** | `openai-responses-ws`、`openai-realtime`、`openai-live`、`gemini-live`、`gemini-live-interactions` | 原生 WS/WSS 会话、Responses 同路径可选兼容 HTTP+WS、OpenAI Realtime ↔ Gemini Live 手动回合文本/音频/普通函数转换，以及 Rust/JS WS filters（[`websocket.toml`](src/core/examples/websocket.toml)、[`websocket-cross.toml`](src/core/examples/websocket-cross.toml)、[`live-protocols.toml`](src/core/examples/live-protocols.toml)）。 |
| **语音（HTTP→WS 与原生 WS）** | `openai-transcriptions`、`openai-speech`、`gemini-speech` ↔ `dashscope-asr-ws`、`dashscope-tts-ws` | 非流式 HTTP→WS 桥接（PCM16/WAV/MP3/Opus/G.711，支持 JSON/text/SRT/WebVTT）以及全双工原生 WS 实时识别/合成（[`speech-bridge.toml`](src/core/examples/speech-bridge.toml)、[`speech-websocket.toml`](src/core/examples/speech-websocket.toml)、[`speech_websocket.py`](src/core/examples/speech_websocket.py)）。 |
| **多模态与媒体** | 图像（生成/编辑）、异步视频（OpenAI / Veo）、Embeddings 与 Rerank（OpenAI / Cohere / DashScope） | typed 图片/音频/视频/文档内容、部分显式跨协议转换、S3 预签名音频 PUT 与私有 S3 分片视频 GET（[`multimodal.toml`](src/core/examples/multimodal.toml)、[`s3-media.toml`](src/core/examples/s3-media.toml)）。 |
| **云端与工具操作** | 传统补全、文本审核、Bedrock Converse、Vertex GenerateContent、`openai-response-compact`、`deepseek-search`、`deepseek-fetch`、Midjourney Proxy（`mj-*`） | Portal/网关目录同步操作；Responses 压缩、DeepSeek 网页工具以及 BYOK 模式 Midjourney JSON 操作（`mj-imagine`、`mj-blend`、`mj-describe`、`mj-shorten`、`mj-edit`、`mj-retexture`、`mj-action`、`mj-modal`、`mj-video`、`mj-tasks`，最多 50 个任务 ID、JSON 上限 4 MiB）。 |

#### 快速示例：Cloudflare Workers AI Clairic

将 [`src/core/examples/clairic.toml`](src/core/examples/clairic.toml) 中的 `YOUR_ACCOUNT_ID` 替换为你的 Cloudflare 账户 ID，设置 `CLOUDFLARE_API_TOKEN` 后运行：

```sh
cargo run --locked -- --config src/core/examples/clairic.toml
curl http://127.0.0.1:8080/v1/clairic \
  -H 'Content-Type: application/json' \
  -d '{"state":"Invoice INV-2291, total 1080 USD.","fields":{"invoice":{"type":"text"},"total":{"type":"number","unit":"USD"}}}'
```

Clairic 按上游最终 `usage.input_tokens` 估价（已包含重复处理与重试；`usage.output_tokens` 记录但价格必须为零）。静态密钥成本报告配置 `[[observability.operation_prices]]`，直接 BYOK 配置 `[[byok.prices]]`，本机预付扣款使用 [`billing-multimodal.toml`](src/core/examples/billing-multimodal.toml) 中的独立价目。Clairic 不支持 SSE、multipart 或聊天/Jev 转换。

### 跨协议转换模式与请求字段规则

跨协议转换默认采用**宽松模式**：优先映射目标支持的设置并应用本地补偿，五种内置文本协议之间自动跳过无对应能力的可选参数与未知顶层扩展。多候选请求只生成一条结果，不重复调用上游。原生透传、鉴权、资源归属与计费校验仍保持严格规则。

如需严格模式，请在 TOML 文件顶部（首个表之前）设置 `strict_protocol_conversion = true`，或在 Rust 网关/客户端配置中设置同名布尔字段。详见[宽松模式报错与降级](docs/protocol-loose-errors.md)和[严格模式对照](docs/protocol-parameter-errors.md#默认宽松转换)。

> 宽松模式注意事项：前台 `store: true` 按无状态处理；图片 URL 可降级为内联数据；OpenAI 语音转 Gemini 未指定格式时默认返回 WAV；OpenAI 向量转 Cohere 未指定 `input_type` 时默认 `search_document`（查询向量请指定 `search_query`）。

对于固定内置跨协议推理路由，可在 `[[routes]]` 之后按精确 `path` 配置请求字段转发或丢弃规则：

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

- `forward`：仅接受顶层字段名，转换前暂存并在常规转换成功后原样附加上游请求（与转换字段冲突时拒绝，不可覆盖模型、流式或 token 上限等控制字段）。
- `drop`：转换前删除指定的 JSON 路径（`/` 开头，`*` 仅匹配数组元素且不能位于末尾）；不存在的字段不报错。
- 仅处理请求 JSON（不涉及 HTTP 头、响应或 SSE），不可在同一路由上与模型调度、BYOK、access/Portal 计费或服务端工具共用。当联邦边缘共享同一 OpenAI Chat Completions 上游的模型时，字段规则会随模型目录在直连 peer 和反向 WSS 隧道上自动同步。

Messages → Chat Completions 支持保留文本型内联 `messages[].role = "system"` 的位置（与顶层 `system` 并存），并将 `is_error: true` 的工具结果映射为 `role: "tool"` 的 JSON `{ "status": "error", "output": ... }`。Gemini GenerateContent / Interactions 仅支持全局系统提示，会拒绝无法保留内联系统消息顺序的请求。

### 编程 Agent 接入示例

- **Claude Code → 本地 Qwen**：见 [`src/core/examples/claude-code-qwen.toml`](src/core/examples/claude-code-qwen.toml)。丢弃无法直接交给本地 Chat API 的 Anthropic 缓存、上下文管理与思考控制字段（不会替 Qwen 开关思考）。建议设 `ENABLE_TOOL_SEARCH=false` 发送完整工具定义（仅 `tool_reference` 无法还原参数）；思考历史中的空 `signature: ""` 视为无签名并保留思考文本，跨协议宽松模式跳过私有签名与 `redacted_thinking`。`safeguards` 需使用原生 Messages 路由。
- **Codex CLI → 本地 Qwen**：使用 [`src/core/examples/codex-qwen.toml`](src/core/examples/codex-qwen.toml) 启动（依赖默认 JavaScript 特性将 `/v1/responses` 转换为 Qwen Chat Completions）：

```sh
cargo run --locked -- --config src/core/examples/codex-qwen.toml
```

将以下配置保存到 `~/.codex/restai.config.toml`，并用 `codex -p restai` 启动：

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

支持流式文本、普通函数工具调用与工具结果回传（使用该 profile 时建议关闭发送命名空间工具的 MCP 服务）。

### 协议覆盖审计与契约测试

原生透传、跨协议转换、供应商用量、成本估算与租户预付扣款是彼此独立的能力；原生可用不代表可跨协议转换或可预付结算。

| 协议族 | 已支持 | 尚未覆盖 / 失败关闭 |
| --- | --- | --- |
| Clairic / Clairic Flash、TypeSafe System One | 原生结构化请求与响应、共享密钥/BYOK 成本报告；具备可信整单上限时可显式开启本机或 Portal v3 预付扣款 | 无可信上限的请求；Jev ↔ Clairic 转换 |
| OpenAI / Cohere / DashScope Embeddings | 文本用量观测、成本估算、固定模型单文本本机分项扣款（Cohere 读取 `meta.billed_units.input_tokens`） | 混合媒体计价、批处理协议、跨厂商任务类型/向量编码通用转换 |
| Cohere / DashScope Rerank | 原生调用；经审计的文本输入 Cohere → DashScope 转换 | 搜索单位、不同模型 token 与多媒体单位的统一扣费 |
| OpenAI Chat / Responses、Anthropic Messages、Gemini GenerateContent / Interactions | 原生 JSON/SSE、受限跨协议转换、可付费文本/工具模式 | Interactions 有界文本扣费证明；状态资源、厂商工具与专属参数的通用转换 |
| 图像、HTTP/WS 语音、视频、实时协议 | 原生及部分跨协议组合；显式按请求或按模态计量配置 | 所有格式/异步任务/实时回合的统一结算；缺少计量证据时不按零费放行 |

详细资料见[协议参数报错与补偿规则](docs/protocol-parameter-errors.md)、[46 个适配器二次复查](docs/protocol-recheck-2026-12-23.md)与[协议兼容性对照表](docs/protocol-compatibility.md)。运行离线契约与 fixtures 校验（不等同于厂商认证）：

```sh
python3 .github/ci/check_protocol_fixtures.py
cargo test --locked -p restai-kernel --all-features --test conformance --test operation_conformance
```

---

## 路由、多 Provider 与联邦

### 简化多 Provider 配置与 `/v1/models`

每个上游 Provider 只需定义一次，入口通过 `provider/model` 引用（完整示例：[`src/core/examples/providers.toml`](src/core/examples/providers.toml)）：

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

客户端请求 `"model": "provider/modela"` 时，网关路由至 `provider` 并在上游去掉前缀发送 `modela`（Gemini 在 `upstream_url` 中使用 `{model}` 占位符）。`GET /v1/models` 返回去重排序后的公开模型列表，复用网关认证与权限过滤，不请求外部供应商目录。

### 模型路由、分层调度与限流重试

- **编译式模型/部署路由**：支持供应商账户共享并发/RPM/TPM、熔断/半开与发送前 fallback（[`src/core/examples/gateway.toml`](src/core/examples/gateway.toml)）。未知模型不会落入隐藏默认上游。
- **分层调度与流量插件**：显式引用 `selector = "restai.tiered_v1"` 按层调度，同层支持加权无放回或加权最少在途，并可通过 Rust 或隔离 QuickJS 插件调整顺序、排除部署或限制重试。详见[路由调度器](docs/routing-scheduler.md)、[流量插件接口](docs/routing-plugins.md)、[`tiered-routing.toml`](src/core/examples/tiered-routing.toml) 与 [`traffic-canary.js`](src/core/examples/traffic-canary.js)。
- **渠道绑定**：可选 API Key + model 亲和绑定，支持实例级严格 LRU、SQLite 持久化、手动指定与可插拔选择策略（[`routing-bindings.toml`](src/core/examples/routing-bindings.toml)）。
- **推理临时限流重试（`inference_retry`）**：默认关闭，按模型路由 → 出站协议 → 全局默认合并。仅对生成前返回 HTTP 429 且确认临时限流的普通 HTTP 推理请求重试，遵守 `Retry-After` 与熔断冷却，窗口最多 8 秒且受原响应头超时约束。分层策略可显式启用[独立额度域切换](docs/routing-scheduler.md)。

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

- **目标级凭据覆盖**：以精确的 `<完整上游 URL>#<上游模型>` 为键、凭据环境变量名为值：`[upstream_api_key_env]` 替换匹配路由/部署的 `api_key_env`；`[upstream_key_env]` 为静态凭据 HTTPS OpenAI 上游附加 `X-RestAI-Upstream-Key` 请求头（不适用于 BYOK）。

### 反向联邦（无公网边缘节点）

当中心无法主动直连边缘、但边缘可出站访问中心时，可使用内置反向隧道——无需 `frp`、中继进程或边缘入站端口。业务客户端继续访问中心的 `/v1/models` 和 `/v1/chat/completions`。同一中心可同时混用直连（`url`）与反向 peer。

**中心**（导入边缘模型；仍需正常配置中心入口鉴权）：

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
data_connections = 2           # 1–8，默认 2，需与边缘一致
streams_per_connection = 16    # 正整数，默认 16（不含控制通道）
```

**边缘**（另行配置本地或内网上游，并将 `local-model` 替换为已配置的模型 ID）：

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
# 启用 access 或 Portal 时需同时设置 service_key_env。
```

关键运维特性：
- **双密钥隔离**：隧道密钥与联邦密钥必须不同且每个边缘独立生成。默认仅开放目录同步与 Chat Completions（JSON 与 SSE），绝不暴露管理接口、任意 URL 或端口转发。
- **反向代理要求（WSS）**：中心 HTTPS 入口须对 `/_restai/federation/v1/tunnel` 转发 HTTP/1.1 WebSocket Upgrade、`Authorization`、子协议和 `X-RestAI-*` 握手头，建议空闲超时 ≥ 60 秒。`ws://` 仅允许 loopback IP 测试地址。边缘私有 CA 通过 `upstream_ca_file` 添加信任。
- **多路复用与稳定性**：每边缘一条控制连接 + N 条承载有界 HTTP/2 流的数据连接；控制断开后目录立即失效并关闭数据连接，边缘退避重连且不重放已发请求。固定长度响应在最后一块正文设置 HTTP/2 `END_STREAM`（详见[长连接稳定性复测](docs/benchmarks/federation/stability/README.md)）。
- **进程亲和性**：隧道池在中心**单进程内** workers 间共享，并计入 `max_connections`。

#### 原生 TCP + TLS + HTTP/2 反向联邦

中心可同时接受 WSS 和原生 TLS 连接。增加独立四层监听（PEM 证书与私钥相对配置文件解析）：

```toml
[federation.tls]
listen = "0.0.0.0:9443"
cert_file = "center-chain.pem"
key_file = "center-key.pem"
```

边缘将 `center_url` 改为 `"tls://center.example.com:9443"`（必须显式指定端口；ALPN `restai-federation-h2-v1`）。绝不自动降级明文。重载可轮换新连接证书，修改监听地址需重启。

#### 同一模型优先内网 GPU，满载溢出云端

在同一模型组中组合联邦边缘（`peer:gpu-1`）与云端 `cloud` Provider（完整示例：[`provider-federation.toml`](src/core/examples/provider-federation.toml)，限制说明见[联邦文档](docs/provider-federation.md)）：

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

准入时若边缘隧道满载或离线，自动调度到已授权云端（请先确认数据合规策略；已派发请求遇到 429 或断流不会自动重放）。另支持 `weighted` 与 `least_inflight`。若只想暴露统一组名，可在 peer 设 `expose_imports = false` 并在入口设 `routing_only = true`。

#### Codex 通过反向隧道使用 Responses WebSocket

可参考 [`federation-codex-center.toml`](src/core/examples/federation-codex-center.toml) 与 [`federation-codex-edge.toml`](src/core/examples/federation-codex-edge.toml)。中心 `openai-responses-ws` 路由指向 `upstream_url = "peer:edge"`，边缘通过 `share_responses_ws_model` 显式授权（`share_models = "all"` 不会授予 WS 权限）。每个客户端 WS 占用一条 HTTP/2 CONNECT 流，跨节点强制 `store=false` 并支持同连接内 `previous_response_id` 续接。中心可设 `websocket_connections = 1`（`< data_connections`）隔离 WS 与 Chat 数据通道。

```toml
# 指向中心的 Codex CLI 配置
model_provider = "restai"
model = "your-responses-model"

[model_providers.restai]
name = "RestAI"
base_url = "http://127.0.0.1:8080/v1"
env_key = "RESTAI_API_KEY"
wire_api = "responses"
supports_websockets = true
```

#### 边缘通过 HTTP CONNECT 或 SOCKS5 代理连接中心

在边缘 `[federation.reverse]` 中添加 `proxy_url`（无需开启 TUN 或系统代理）：

```toml
proxy_url = "http://127.0.0.1:7890"    # HTTP CONNECT（支持 Basic 认证）
# proxy_url = "socks5://127.0.0.1:1080" # SOCKS5（由代理解析中心域名）
proxy_username = "edge-user"
proxy_password_env = "RESTAI_EDGE_PROXY_PASSWORD"
```

作用于全部控制与数据隧道连接，同时保持 `center_url` 的 TLS/WSS 证书校验。

---

## Token 计数、计费、BYOK 与 Portal

### Count Tokens 与开源模型本地 Tokenizer

原生支持 Anthropic `/v1/messages/count_tokens`、Gemini `:countTokens`、OpenAI Responses `/v1/responses/input_tokens`，并提供 Chat Completions / Interactions 的网关计数扩展——复用路由与权限，不触发实际生成。

开源模型可通过 `[[token_counting.tokenizers]]` 绑定本地 Hugging Face `tokenizer.json`（BPE / WordPiece / Unigram）与真实 chat template（示例：[`count-tokens.toml`](src/core/examples/count-tokens.toml)）。构建时需显式启用 `--features local-tokenizers`；缺少模板或遇到不支持输入时失败关闭，不以字符比例冒充准确计数。

### 请求级 BYOK

默认关闭、按路由显式启用（[`byok.toml`](src/core/examples/byok.toml)、[`openrouter-byok.toml`](src/core/examples/openrouter-byok.toml)、[`openrouter_byok.py`](src/core/examples/openrouter_byok.py)）。客户端每次请求携带自己的上游 API Key，网关完成协议转换、JSON/SSE 用量采集与按配置价目的费用估算，不代扣平台余额，也不持久化用户密钥。

### 计费与账本后端

支持三种账本模式，互不重复扣款：

1. **本机独占账本（单机）**：独占 WAL 记账，支持单价（[`access.toml`](src/core/examples/access.toml)）、分项销售价（[`billing-settlement.toml`](src/core/examples/billing-settlement.toml)）、只读试算（[`billing-preview.toml`](src/core/examples/billing-preview.toml)）、语音/视频/结构化决策多模态预付（[`billing-multimodal.toml`](src/core/examples/billing-multimodal.toml)、[`video-billing.toml`](src/core/examples/video-billing.toml)），以及只读回执文件的 `UNKNOWN` 自动对账。
2. **PostgreSQL 直连账本（多网关无 Portal）**：启用 `--features postgres-ledger` 在多网关间共享余额并使用本机鉴权。见 [`postgres-ledger.toml`](src/core/examples/postgres-ledger.toml) 与[部署及对账说明](docs/postgres-ledger.md)。
3. **外部 Portal（`restai-portal`）**：在线校验热 Key、中心预授权额度、本地可信计价、独占 WAL 与批量幂等结算，不同步完整用户或 Key 表（[`portal.toml`](src/core/examples/portal.toml)）。可通过 `restai --portal-contract` 导出契约信息供 Portal 的 `pnpm gateway:check` 校验。支持分组销售、按输入动态预留、批量授信、流式增额及 `UNKNOWN` 自动对账。详见[计费设计文档](docs/billing-design.md)。

---

## 扩展能力：Server Tools（MCP）与插件

### Server Tools（HTTP MCP）

将管理员预授权的 **HTTP MCP** 服务注册到 `server_tools`（[`src/core/examples/server_tools.toml`](src/core/examples/server_tools.toml)）。网关自动发现允许的只读工具、注入函数定义、执行多轮 `tools/call` 续接、逐轮计量并支持取消与原子重载。兼容 MCP `2026-07-28` / `2025-11-25` 及 JSON/SSE 工具响应。文本、图片、音频、内联资源与资源链接以有界 JSON 返回模型（网关不主动抓取资源链接）；下游 SSE 输出最终回答。不支持 stdio、任意 REST/JS 执行器或自动批准写操作。

### JavaScript / Rust 自定义协议与过滤器

- **协议与过滤器**：可通过 Rust `ProtocolAdapter`（[`custom_protocol.rs`](src/core/examples/custom_protocol.rs)）或 QuickJS `protocol` 对象（[`javascript.toml`](src/core/examples/javascript.toml)、[`custom_protocol.js`](src/core/examples/custom_protocol.js)）扩展私有协议及请求/响应/SSE/WS 过滤逻辑。
- **QuickJS 运行时**：默认启用（可用 `--no-default-features --features protocols` 移除）。内置受 origin 白名单与次数/并发/体积/超时约束的异步 `fetch`（默认禁网）、njs 风格 `Buffer`、`crypto`/WebCrypto、`TextEncoder`/`Decoder`、`querystring`、`zlib`、只读 XML 及显式授权的异步 `fs` / `process.env` 子集（[`standard_library.toml`](src/core/examples/standard_library.toml)）。
- **Rust 宿主 JSON/协议 API**：支持局部 SIMD 提取、原文替换、内置协议 JSON/SSE 编解码与流式 `state.append`（[`host_protocol.toml`](src/core/examples/host_protocol.toml)）。
- **SSE 流结束钩子**。Rust 的 `on_sse_end`、`on_sse_end_async` 和 QuickJS 的 `hooks.on_sse_end(_, state, ctx)` 可在协议正常结束或接受 EOF 时补发缓存事件。补发内容继续经过后续过滤器。遇到 `[DONE]` 等终止标记时，应先输出缓存文本再转发标记。见 [SDK 用法](src/embed/README.md#sse-流结束钩子)。
- **观测钩子（`on_billing`）**：读取转换前上游用量并合并累计 token/cache/金额快照（仅用于观测，并非自动扣费或 exactly-once 结算）。
- **执行模型**：默认运行在有界专用 executor（支持低延迟 inline 模式），具备进程内 bytecode cache、标准库惰性加载与批量 SSE 投递；每会话独立 runtime/context，脚本更新需显式重载配置。

---

## 运维、热重载与可观测性

### 默认配置与显式热重载

不传 `-c` / `--config` 时，启动、校验（`-t` / `--check`）与重载（`-s reload` / `--signal reload`）均读取**当前工作目录**的 `restai.toml`。修改配置文件不会自动重载。

```sh
cargo build --locked --release
# 终端一：启动网关
./target/release/restai

# 终端二：修改 restai.toml 后先校验再原子重载
./target/release/restai -t
./target/release/restai -s reload
```

指定其他配置文件时，启动与重载须使用同一路径：

```sh
./target/release/restai -c /absolute/path/gateway.toml
./target/release/restai -c /absolute/path/gateway.toml -s reload
```

解析、密钥、协议或 JS 校验失败时返回非零退出码，**旧配置继续提供服务**。

| 配置项 | 重载行为 |
| --- | --- |
| 路由、协议、上游地址、模型、`stream`、filters | 后续请求生效（含已有 keep-alive 连接上的下一请求） |
| 网关/上游密钥环境变量名、JS 源码与权限 | 重新读取**运行中服务进程**的环境变量并重新安装脚本 |
| 大小上限、请求超时、上游建连超时、缓冲池参数 | 后续请求使用新配置，已开始的请求/SSE 保持原快照 |
| `header_timeout_secs`、`downstream_write_timeout_secs` | 仅新连接生效 |
| `upstream_ca_file`、连接池分片/自适应上限、`upstream_max_connecting` | 参数与 CA 内容未变时保留原连接池；变化时创建新池（旧 SSE 在旧池排空） |
| `shutdown_timeout_secs` | 后续退出时生效 |
| `listen`、`workers`、`max_connections`、`max_inflight` | 不支持在线修改；整个重载被拒绝，需重启 |

**控制通道安全**：重载通过带 256-bit 随机令牌的 loopback TCP 实现，跨平台支持 Linux、macOS 与 Windows（不依赖 `kill -HUP`）。运行时在配置文件旁生成 `<配置文件名>.control.json`（Unix 权限 `0600`，Windows 继承目录 ACL），正常退出时自动删除。请确保配置目录仅对可信用户可写、切勿提交该文件；异常崩溃残留时须确认旧进程已退出再手动清理。

### Access / Error 日志

独立的 `[logging.access]` 与 `[logging.error]` 支持 JSONL 或文本格式、按大小/时间轮换、历史保留，以及文件、stdout/stderr、syslog UDP 多目标输出；由共享有界后台线程写入，不阻塞网络 worker。默认关闭，配置示例见 [`restai.toml`](restai.toml)。

### OpenTelemetry 与指标

通过 `--features otel` 开启实例级 OTLP/HTTP Traces 与 Metrics（含 Duration、TTFT、TTFB、TPS 及条件式 TPOT 估算），并保留 Prometheus 指标、W3C trace 透传、JSONL 报告、readiness 端点与 Rust `Observer` 钩子。示例见 [`src/core/examples/otel.toml`](src/core/examples/otel.toml)。

---

## 引擎架构、性能与边界

### 核心运行时实现

| 模块 | 实现 |
| --- | --- |
| **事件循环** | 每个 OS worker 独立 Tokio current-thread runtime（Linux `epoll`、macOS/BSD `kqueue`、Windows `IOCP`），共享非阻塞监听 socket |
| **请求状态机** | `Accepted → Reading → Routing → Connecting → Headers → Streaming → Completed`；`Failed` / `Cancelled` 为终态 |
| **内存与缓冲** | 请求级 RAII；有界可回收 `BytesMut` 池（仅在唯一所有权时回收，大缓冲不长期保留）；不可变 `Bytes` 链 |
| **SSE 编解码** | 增量 UTF-8、BOM、LF/CRLF/CR、多行 `data`、comment、`event`/`id`/`retry`、事件大小上限、截断与终止校验 |
| **流式与背压** | pull-based 背压，无无界 channel；下游断开立即释放上游 `reqwest` 流；转换模式支持心跳；原始直通字节保真 |
| **准入与隔离** | 全局连接、独立 `max_reading` 读体与 `max_inflight` 执行信号量；可选 `max_route_inflight` / `max_upstream_inflight`；共享 `max_buffered_body_bytes`（默认 128 MiB） |
| **JSON 快速路径** | 按需扫描、SIMD 字节搜索与 UTF-8 校验、`simd-json` 借用 tape、worker scratch 复用、零 DOM 别名/stream 切片改写、融合 SSE `transcode_into` |

### 上游性能与资源隔离

- **非阻塞 CLI 日志**：独立线程 + 有界丢弃队列（1024 条 × 16 KiB 上限），stdout 拥塞时丢日志而非反压网络请求，恢复后汇报累计丢弃/截断数。
- **CPU 卸载**：无 JSON hook 的内置跨协议 JSON 转换超过 `json_offload_threshold_bytes`（默认 64 KiB）时移出网络 reactor，由全局有界池（`clamp(workers, 1, 16)`）执行。
- **HTTPS 连接池扩展**：支持 `upstream_pool_shards`（1..=16，默认 1）与按 origin 在途负载自适应扩池（`upstream_pool_max_shards` / `upstream_pool_target_requests`，默认 100）。`upstream_max_connecting`（默认 16）限制单 worker 代际的新建 TCP/TLS 并发数。
- **有界尾部 Drain**：错误体与转换 SSE 终止后异步 drain（默认最多 200 ms / 64 KiB，全局最多 `min(max_inflight, 32)` 任务），在不延迟响应或 `[DONE]` 的前提下尽量复用连接。
- **推理执行时间**：普通 HTTP 模型推理持续等待上游响应头、完整 JSON 或 SSE 结束，不再因推理耗时或流式空闲中断请求；断开连接、显式取消、上游错误、并发/内存预算以及客户端读体/限流重试/WebSocket 等专属超时仍正常生效。

### 零拷贝的准确范围

同协议 SSE 透传直接共享上游 `Bytes`；同协议、无需转换/hook/同步计量的普通响应逐块共享 `Bytes` 转发而不整包缓冲；单事件 SSE 编码使用 payload slice 与 buffer chain，同批已就绪小事件最多合并为 64 KiB 连续 HTTP frame。这属于**用户态减少复制**，而非 Linux `splice`/`sendfile` 内核零拷贝。跨协议 JSON 转换必然涉及解析与重编码，TLS 亦不宣称内核零拷贝。

### 支持范围与已知限制

- 跨协议对话转换覆盖单 choice/candidate 的文本/system、函数工具定义/调用/结果、token 上限、`temperature`/`top_p`、`stop`、`tool_choice`、流结束原因与基本 usage。
- Anthropic 目标要求显式传入 `max_tokens`（网关不会暗中填充可能扩大费用的默认值）。缓存输入 token 计入输入总量，厂商私有的缓存/推理细分不保证无损映射。
- 同协议透传保留未知 JSON 字段与原始 SSE 字节，但并非任意 HTTP 头透明代理（不会自动转发 Anthropic beta 等扩展头）。
- worker 为线程而非 fork 进程；暂不支持监听地址/worker 热切换、动态 `.so`/WASM 插件、下游 HTTP/2/TLS 终止、跨节点配额同步、内置 OTLP 后台或完整管理控制面。

---

## 验证与基准测试

```sh
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked --all-targets
cargo run --locked -- --config restai.toml --check
cargo build --locked --bins --examples
python3 .github/ci/smoke.py

# 离线联邦与 WebSocket 测试
cargo test --locked -p restai --test federation --test websocket

# 本地微基准（SSE codec、JSON 吞吐与内存分配）
cargo run --locked --release --example codec_bench -- 1000000
cargo run --locked --release --example json_bench -- 300000
cargo run --locked --release --example json_allocations
```

测试全部使用真实本地 HTTP 上游，不调用外部模型，覆盖增量流式转发、取消与并发名额释放、截断、凭据脱敏、插件生命周期及协议转换矩阵。微基准仅测量编解码热路径，不代表端到端代理并发吞吐、尾延迟或与 NGINX 的对比结论。

---

## 开源协议

本项目基于 [MIT License](LICENSE) 开源。

# Gemini Interactions API

实现与 schema 复核：2026-10-18。本实现使用 Google 官方 OpenAPI 的 **steps schema**，与 GenerateContent 独立；不是把接口 URL 换个名字。支持范围以本文和测试为准，不代表真实线上模型或所有历史 Beta schema 已验收。

## 编译和装配

`protocol-gemini` 同时提供 `gemini`、`gemini-interactions` 和 Interactions 原生资源操作。CLI 默认启用；embed 需启用 feature 并使用 `Registry::builtins()` 或显式注册 `protocol::interactions::Adapter`。客户端 `compiled_protocols()` 也包含 `gemini-interactions`。

- `gemini`：模型位于 URL，GenerateContent / StreamGenerateContent。
- `gemini-interactions`：固定 `/interactions` URL，模型位于 JSON `model`；流选择来自 JSON `stream`，流与非流使用同一 URL。允许配置 `upstream_model` 覆盖模型别名。
- 上游认证使用独立 `x-goog-api-key`；不转发客户端 Authorization/Cookie/任意头。

配置示例见 `src/core/examples/gemini-interactions.toml`。示例只指向本地 mock，不会调用付费模型；真实部署替换完整 endpoint、模型与密钥引用。

## 能力与准确限制

| 路径 | 实现 |
| --- | --- |
| 原生 model → model | JSON/SSE 原文透传；保留未知字段、thinking、托管工具、媒体和后台状态；model/stream 可按路由改写 |
| 原生 agent → agent | 不注入 model；固定同协议路由，必须省略 upstream_model，不能挂模型路由或请求 JSON hook |
| Interactions ↔ OpenAI Chat / Responses / Anthropic / GenerateContent | 无状态文本、system_instruction、函数 tools/calls/results、token limit、temperature/top_p、stop_sequences（目标有等价能力时）和 tool_choice |
| 转换后的 JSON | `steps` 中的 thought（无签名文本推理）/model_output/function_call；completed/requires_action 与基础 usage |
| 转换后的 SSE | interaction.created、step.start/delta/stop、interaction.status_update、interaction.completed；thought_summary、文本增量及并行函数参数 |
| get / delete / cancel | 原生显式资源路由；安全 `{id}` 绑定；不注入 model，不自动轮询或重放 |
| 客户端 Rust/WASM/FFI Session | 聊天 JSON/SSE 与原生 Agent 身份；资源操作仍由原生宿主传输，不是聊天 Session |

跨协议请求主动写 `store=false`。`input` 支持字符串、text content、text content list、以及 user_input/model_output/function_call/function_result step list；不捏造旧 Beta 的 role/content 或 outputs/content.* 兼容格式。

Interactions 客户端转换到其他协议时，调用方可以省略 `store`；无状态语义由转换解码器保证，不再套用原生透传的显式 `store=false` 校验。原生 Interactions → Interactions 的共享凭据隔离要求不变；校验在模型路由选定实际渠道后执行，并使用请求 hook 修改后的有效输入。显式 `store=true`、后台执行等无法等价转换的语义仍被拒绝，不能静默降级为无状态请求。

无签名的上游文本推理（例如 OpenAI 兼容响应的 `reasoning_content`）独立转换为 `thought.summary`，SSE 使用 `thought_summary` 增量；不会混入最终答案，也不会伪造 Google `signature`。响应解码支持无签名 thought；请求历史中的 thought、供应商绑定的签名、redacted/encrypted reasoning 仍不跨供应商映射。2026-10-29 核对官方 OpenAPI：ThoughtStep 仅必需 `type`，`signature` 可省略。原生同协议透传继续原样保留签名。

以下能力**只能走原生透传**：previous_interaction_id、store=true/background=true、Agent、provider tools、签名/加密推理、structured output、安全配置、媒体输入输出、结构化多模态函数结果与带语义的错误工具结果。转换只接受文本/对象函数结果，不静默丢弃媒体、引用或签名。

`incomplete` 没有足够原因信息来无损区分 canonical length/content-filter 等终态，因此当前转换明确拒绝，原生路径保留。跨协议 refusal、不能等价表示的结束原因同样拒绝。若模型返回签名 thought 或私有 provider steps，须使用原生路由；本适配器不会主动改变模型推理设置来隐藏它们。

网关 MCP `server_tools` 尚未为 Interactions 增加原生续接契约，配置会拒绝，不能把供应商托管 MCP 和网关 MCP 编排混为一谈。

## 资源路由

适配器名称：

- `gemini-interaction-get`：GET；同一路由亦允许 DELETE。
- `gemini-interaction-delete`：显式 DELETE。
- `gemini-interaction-cancel`：POST。

沿用 operation 路由的固定 `upstream_model` 配置契约；这里只是必需的路由/观测标签，不写入 GET/DELETE/cancel 请求体。取消不会注入模型、不重试，也不承诺远端事务回滚。

不实现 GET stream、last_event_id/continuation_token 恢复、自动轮询、webhook 或重新发送；目前资源操作拒绝客户端 query，以免把断点流错误地当作完整新流。普通创建请求也不继承任意客户端 query/header。

## 用量与安全

- 观察累计 `usage` / `metadata.total_usage`；不把 per-step `step_usage` 累加成重复费用。
- input 观察值包含 total_input_tokens + total_tool_use_tokens；output 包含 total_output_tokens + total_thought_tokens；使用 checked arithmetic，并验证已提供的 total_tokens 与 cached 关系。原始 usage 细分保留在 billing metadata。
- **仅支持用量观察，不提供 bounded_text_tools 财务证明。**使用 Interactions 上游的严格预付费/TPM 路由在配置期拒绝；不能把 agent/grounding/媒体的 token 外费用伪装成免费。
- 多租户共享 provider 凭据下，原生创建必须明确 store=false，拒绝 Agent、后台执行、provider tools 和 URI 资源引用；previous_interaction_id 等状态引用拒绝。资源路由因为没有持久化归属库而拒绝挂入共享 access。HostManaged / 单主体部署必须自行校验上游资源归属。
- SSE 转换限制单事件、128 steps 和累计保留内容/工具参数大小；校验事件类型、step 生命周期、工具 ID、终态身份与可选终态内容；截断或不支持事件失败关闭；面向 Interactions 客户端的转换流使用带 `event_type=error` 的原生 ErrorEvent，不伪造成功终态。
- 原生网关 SSE 保持既有不解释供应商事件的字节透传语义；客户端 Session 另检查原生成功终态和截断。

## 验证与源码

- kernel：`src/kernel/src/protocol/interactions/{mod,request,response,stream}.rs`。
- native：复用唯一 gateway_runtime 引擎、原有连接池、预算、取消和错误脱敏路径。
- 测试：`src/kernel/tests/interactions.rs`、`src/embed/tests/interactions.rs`、客户端 feature 测试。

```sh
cargo test --offline --locked -p restai-kernel --all-features --test interactions
cargo test --offline --locked -p restai-embed --all-features --test interactions
cargo run --offline --locked -- --config src/core/examples/gemini-interactions.toml --check
```

协议依据为 Google 官方文档和 `https://ai.google.dev/static/api/interactions.openapi.json`。来源与读取时 SHA-256 见 `gemini-interactions-sources.json`；远程 schema 会变动，该 hash 不代表厂商永远锁定的版本。所有本地测试使用 fixtures/mock，没有真实 API 凭据或厂商线上认证。

本地创建请求演示（资源路由仅做配置演示，mock 不持久化资源）：

```sh
# 终端一
cargo run --offline --locked --example mock_upstream
# 终端二
cargo run --offline --locked -- --config src/core/examples/gemini-interactions.toml
# 终端三
curl -N http://127.0.0.1:8080/v1/chat/completions -H 'Content-Type: application/json' -d '{"model":"alias","messages":[{"role":"user","content":"hello"}],"max_tokens":32,"stream":true}'
```

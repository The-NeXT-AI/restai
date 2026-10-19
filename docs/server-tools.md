# Server Tools：直接使用 HTTP MCP

实现日期：2026-10-18。本文描述**当前实现**，替代 2026-10-17 的多执行器设计提案。

`server_tools` 现在只接入 **HTTP MCP（Streamable HTTP）**。不新增普通 REST JSON、Rust handler、JavaScript 或 stdio 工具协议，也不要求用户部署 restai 专有信封。用户已有的 HTTP MCP 服务可直接注册。

## 1. 执行方式

```text
普通 OpenAI Chat / OpenAI Responses / Anthropic / Gemini 请求
  → 现有鉴权、读体和逻辑请求准入
  → 路由允许的 MCP profile（可由请求进一步缩小）
  → MCP server/discover 或 legacy initialize
  → tools/list → 校验并固定目录 → 注入模型函数定义
  → 模型返回完整工具调用批次
  → 整批 schema/ID/授权/预算校验
  → MCP tools/call（受限并行，结果按模型调用顺序归位）
  → 完整上游原生 assistant turn + 工具结果
  → 同一部署下一次推理
  → 最终答案 + 跨轮累计 usage
```

MCP 是网关与用户工具服务之间的协议，不是模型生成协议。供应商仍看到普通函数定义；看不到工具 URL、MCP token、租户授权或网关 API key。供应商自己托管的搜索/MCP 属于另一类能力，不由本功能冒充或强制互转。

未安装 MCP 配置时，普通原字节/SSE/融合转码路径保留；没有新增逐 token MCP 查表或网络调用。CLI 和 embed 使用同一个原生引擎及 `send_inference` 发送原语，kernel/WASM 不增加原生依赖。

## 2. 配置自己的 MCP 服务

完整示例为 `src/core/examples/server_tools.toml`。生产环境将工具 URL 改为自己的 HTTPS MCP endpoint；以下是配置的工具部分，可加在已有 `routes` 后：

```toml
[server_tools]
max_inflight_runs = 64
max_inflight_calls = 128
max_buffered_bytes = 67108864

[[server_tools.servers]]
id = "knowledge"
url = "https://mcp.example.com/mcp"
credential_ref = "KNOWLEDGE_MCP_TOKEN"
allowed_tools = ["search_documents"]
preauthorized_read_only = true
protocol_versions = ["2026-07-28", "2025-11-25"]
max_inflight = 16

[[server_tools.profiles]]
id = "support"
servers = ["knowledge"]
# 可进一步限制到 server_id.remote_tool_name；省略时采用各 server 的 allowlist。
tools = ["knowledge.search_documents"]
max_inference_rounds = 4
max_tool_calls = 8
max_parallel_calls = 2
max_round_output_tokens = 1024
max_total_output_tokens = 4096
max_arguments_bytes = 65536
max_result_bytes = 262144
max_history_bytes = 2097152
max_tool_timeout_ms = 10000
max_run_timeout_ms = 60000

[[server_tools.routes]]
path = "/v1/chat/completions"
profiles = ["support"]
default_profile = "support"
```

关键契约：

- `id` 只用于本地服务身份，工具直接使用远端 `tools/list`/`tools/call`，没有 `executor`、`transport` 或专有 HTTP body 配置。
- `allowed_tools` 是**显式预授权的只读工具列表**，不能为空。`preauthorized_read_only = true` 是管理员的权限与行为确认，不信任服务自行提供的 readOnlyHint/destructiveHint。
- 缺省只允许 HTTPS 公网地址。开发/企业内网服务可逐服务设置 `allow_http = true`、`allow_private_network = true`；两者独立，元数据/link-local 等地址仍受限制。
- CLI 的 `credential_ref` 从环境读取；embed 通过配置的 `SecretProvider` 解析。凭据只在安装/重载时读取，不转发下游 Authorization/Cookie。
- 可将 `protocol_versions` 限定为 `["2025-11-25"]` 直接连接旧服务，不先探测新版。
- `default_profile` 让普通 SDK 不添加任何扩展字段就能使用工具。可不设置默认 profile，按请求选择。
- 所有新增配置使用独立 sidecar；不修改原 `Config`、`GatewayConfig`、`Route` 的公开 Rust struct 构造布局，不要求 `config_version = 2`。

## 3. 启动、检查与重载

```sh
# 只离线校验，不连接 MCP，不要求真实 API/MCP 密钥
cargo run --offline --locked -- --config src/core/examples/server_tools.toml --check

# 使用部署者自己的 MCP 服务和模型 endpoint
export KNOWLEDGE_MCP_TOKEN='你的 MCP 服务 token'
cargo run --locked -- --config /absolute/path/restai.toml

# 显式重载会发布新 MCP 目录代际
./target/debug/restai --config /absolute/path/restai.toml -s reload
```

CLI 使用 `runtime::load_config` 加载主配置与 MCP sidecar。直接调用旧 `Config::load` 遇到 `server_tools` 会拒绝，而不是默默丢掉工具权限；SDK 可以调用 `server_tools::load_config` 获取 `(Config, Option<ServerToolsConfig>)` 再注册。

现有准备 API 是同步的，因此**工具发现采用首次使用时有界加载**，而不是在同步启动函数中阻塞联网。配置/schema引用/本地凭据在准备期校验；首次运行的握手、目录发现计入 Run deadline。远端不可用时启动可以成功，但相关 Run 会失败；`/readyz` 不验证远端 MCP 可达性。

工具目录按配置身份、服务及凭据代际固定并跨 worker 共享，首次成功后不因远端列表变化自动替换。普通 embed request-policy reload 保留 MCP 目录；显式 MCP reload 刷新目录。目录带来的首次请求延迟需要计入部署评估。

## 4. 请求级选择

默认 profile 生效时，请求仍是原生模型 API body。必须提供正数输出上限（各协议对应 max_tokens/max_output_tokens/maxOutputTokens），且首版输入为文本。

```json
{
  "model": "support-model",
  "messages": [{"role": "user", "content": "查找退款规则"}],
  "max_tokens": 1024,
  "stream": true,
  "stream_options": {"include_usage": true},
  "_restai": {
    "server_tools": {
      "profile": "support",
      "allow": ["knowledge.search_documents"],
      "max_tool_calls": 2,
      "max_total_output_tokens": 2048
    }
  }
}
```

`_restai` 在转换/计量前移除，不发送到上游。请求只能收紧路由、profile 和服务已有 allowlist；不能提交 URL、token、schema、代码或自行绑定租户。未知 profile/越权工具拒绝，次数/token 上限不得超过 profile。

`{"_restai":{"server_tools":{"mode":"off"}}}` 关闭本次网关工具编排；`tool_choice: "none"` 在已选工具模式下不发现/调用 MCP。首版不混用用户自行携带的 client tools，也不支持强制选择某个工具；这些情况在发送模型前拒绝。

## 5. 多租户权限

启用原生 `access` 时，每个 profile 都必须显式配置以下两个 allowlist：

```toml
[[server_tools.profiles]]
id = "support"
servers = ["knowledge"]
tenant_ids = [1]
credential_ids = [7]
```

执行前使用已有认证流程产生的 `(tenant_id, credential_id)` 校验；不信任 `HostContext.metadata`、模型参数或 X-Tenant-ID。只通过认证但不在工具 profile 名单中的 key 得到 403，且不触发工具发现。

旧 gateway key 或 `AuthPolicy::HostManaged` 使用部署者授权的单主体服务配置；HostManaged 宿主必须先完成认证。自定义多租户身份/动态 OAuth 不通过 metadata 自动获得信任。

## 6. Embed / Rust SDK

```rust,ignore
let gateway = EmbeddedGateway::builder(gateway_config)
    .registry(Registry::builtins())
    .auth(AuthPolicy::HostManaged)
    .server_tools(mcp_config)
    .secrets(secret_provider)
    .build()
    .await?;

// 普通重载保留现有 MCP 配置和目录。
gateway.control().reload(next_gateway_config).await?;

// 同时原子替换请求策略与 MCP 配置；None 为关闭新请求的 MCP 支持。
gateway.control()
    .reload_server_tools(next_gateway_config, Some(next_mcp_config))
    .await?;
```

也可通过 `Registry::register_server_tools(config)` 安装，供现有 CLI/Rust `Gateway::new` 使用。重复安装返回错误，避免配置顺序悄悄覆盖安全策略。`restai`、`restai_embed`、`restai_gateway_runtime` 均导出 `server_tools` 类型。

配置发布失败时旧快照继续服务。已开始 Run/输出继续持有旧快照及名额；reload 不是强制撤销已经发送的数据或调用。全局工具容量/字节预算、已存在 server 的并发上限改变要求重启，不通过 reload 清零资源占用。

## 7. HTTP MCP 兼容范围

| 项目 | 当前行为 |
| --- | --- |
| `2026-07-28` | server/discover；每请求 `_meta`、MCP-Protocol-Version、Mcp-Method、适用时 Mcp-Name；POST 接受 JSON/SSE |
| `2025-11-25` | initialize → notifications/initialized；保存该 Run 的 Mcp-Session-Id，成功结束后有界 DELETE |
| 自动兼容 | 探测失败检查结构化错误；现代 HeaderMismatch/MissingCapability 不错误降级；不重试业务调用 |
| 目录 | tools/list 分页，大小/数量/重复 cursor 限制；配置与凭据代际固定；JSON-RPC ID 精确关联 |
| 调用 | tools/call；支持 text、structuredContent、isError，校验 outputSchema；不抓取资源 URL |
| SSE | 使用共享增量 framing；进度关联本次 progressToken；拒绝服务发起的独立请求和错误 ID |
| x-mcp-header | 校验静态参数路径、唯一安全头名、基础类型、安全整数范围；按规范镜像和 Base64 编码 |
| 输入交互 | input_required/elicitation/sampling 不自动批准或执行，明确失败；不宣称支持完整 MCP 交互能力 |

没有实现旧 `2024-11-05` 双 endpoint HTTP+SSE、stdio、GET subscription/resume、legacy session 重建重发、自动 OAuth 交互、resources/prompts、长任务扩展。取消/失败只关闭本地网络资源，不启动脱离请求的清理任务；远端 legacy session 由服务的过期机制回收。

Schema 使用有界、失败关闭的子集：对象/数组/基础类型、properties/required/additionalProperties/items、enum/const、allOf/anyOf/oneOf、长度/数量/数值边界、无环本地 `$ref`。不抓取远程引用；pattern、format、unevaluatedProperties 等未知约束不忽略，含不支持 schema 的工具从可用目录排除。最终没有获准工具时请求失败，不静默当作无工具回答。模型供应商仍可能只支持其中一部分 Schema 方言，兼容性须按实际上游验收，不声称对任意 MCP Schema 都能跨供应商转换。

## 8. 多轮推理、计量与错误

- 逻辑请求只认证、计请求速率和占租户执行名额一次。每轮推理独立申请部署/账户 RPM、TPM、并发和 escrow reservation；工具等待不占模型 origin/deployment 名额。
- 首次选择后固定部署，后续轮重新准入但不跨 provider fallback；已发送推理和 tools/call 不自动重放。
- 每轮必须有完整可信 input/output usage；跨轮 checked_add，而不是对累计快照重复 merge。最终 usage 包含中间轮、工具参数以及每轮重发的上下文。
- 单轮输出上限取请求、profile 和剩余总输出的最小值。最后允许推理轮仍返回工具时，不再执行无法继续回答的工具。
- 已完成轮立即独立结算。后续工具/模型/编码失败不冲掉前轮费用；未获得最终 usage 的已发送轮保持现有 unknown escrow 语义。
- 保存上游原生 assistant 内容、工具 ID 和顺序；无计量模式保留 Gemini thoughtSignature 等 opaque 续接数据。严格 paid/TPM 对无法证明的签名/思考/推理块失败关闭，不放宽现有计量证明。
- 托管搜索/代码执行等 token 外工具收费不在本实现的计量范围，不伪装成普通函数免费执行。

全局 max_inflight_runs/max_inflight_calls、单服务并发和工具字节预留跨 worker/reload 共享。每 Run 预留历史、最大结果集合、目录和最终回答的编码字节预算，目录缓存另计；因此实例可能先触及字节预算而不是请求数量上限。预算不是总 RSS/JSON DOM/HTTP/TLS 内存硬限制。

指标新增 `restai_mcp_inflight_runs`、`restai_mcp_inflight_exchanges`、`restai_mcp_reserved_bytes`。现有 request report 记录跨轮汇总 usage；不默认记录工具参数/结果。严格持久审批审计和逐工具 trace span 尚未实现。

## 9. SSE 的准确保证

当前为 **answer-only / turn-buffered**：上游每轮采用普通 JSON 完整消费，工具循环完成后由既有下游 encoder 输出最终 SSE。普通客户端不会看到内部 tool_calls，因此不会再次执行同一工具。

- 只输出一次逻辑消息开始/finish/终止，最终聚合 usage 遵循客户端的 include_usage 选择。
- SSE body 首次轮询才执行 Run，持有请求/工具名额与预算；下游丢弃 body 会取消当前推理/工具，不创建无界 channel 或 detached task。
- 等待期间有心跳；工具失败在已经提交的 SSE 内返回脱敏 error，不伪造成功 `[DONE]`。
- **不是最终回答逐 token 实时生成**，TTFT 包含工具等待及最终轮缓冲。需要真正跨轮进度/人工审批的专用 Run API 仍是后续能力。
- 首版流式最终内容为文本；不支持混合客户端工具、多模态工具结果或原生 refusal/tool progress 显示。

## 10. 安全与限制

HTTPS 验证、私有 CA、禁环境代理/重定向、实际 DNS 解析地址校验、IPv4/IPv6 私网控制、请求/结果/目录/验证工作量限制均在原生层执行。API key、模型 key、MCP key 分离；不在工具/模型请求中透传客户端头，不访问远端 `$ref` 或结果资源链接。

工具描述/结果仍可能包含提示注入，不能视作 system 指令或授权。只读操作也可能泄漏数据；部署者需使用最小权限 MCP token，并在工具服务中实施行级/租户数据授权。`preauthorized_read_only` 是管理员承诺，不是代码沙箱或无副作用证明。HTTP POST 取消不表示远端事务回滚。

当前不包含：写/删除/支付工具审批、自助管理 API、动态工具发布、完整 OAuth 2.1 客户端、MCP 最新所有扩展、供应商托管 server tools 的无损互转。真实供应商/远程服务兼容性需部署者提供凭据后另行 smoke；本地 mock 不等于这些服务都已经验证。

## 11. 源码与验证

实现 owner：

- `src/gateway_runtime/src/extensions/server_tools/`：配置、MCP HTTP、schema、地址与资源预算、目录/调用、原生续接。
- `src/gateway_runtime/src/gateway/engine/server_tools.rs`：多轮编排，复用 shared send/meter/output 生命周期。
- `src/gateway_runtime/src/governance/access/mod.rs`：同一逻辑执行 permit 下的新逐轮票据。
- `src/gateway_runtime/src/integrations/control.rs`：Builder 配置和原子 MCP reload。
- `src/core/tests/server_tools.rs`：实际 HTTP MCP/模型 mock 与 CLI 测试。

```sh
cargo test --offline --locked -p restai --test server_tools
cargo test --offline --locked -p restai-gateway-runtime --all-features server_tools
cargo test --offline --locked --workspace --all-features
cargo test --offline --locked --workspace --no-default-features
cargo clippy --offline --locked --workspace --all-features --all-targets -- -D warnings
python3 scripts/check_shared_boundaries.py
```

MCP 协议依据（2026-10-17/18 直接核对官方文档）：

- `https://modelcontextprotocol.io/specification/2026-07-28/server/discover`
- `https://modelcontextprotocol.io/specification/2026-07-28/server/tools`
- `https://modelcontextprotocol.io/specification/2026-07-28/basic/index`
- `https://modelcontextprotocol.io/specification/2026-07-28/basic/transports/streamable-http`
- `https://modelcontextprotocol.io/specification/2026-07-28/basic/versioning`
- `https://modelcontextprotocol.io/specification/2025-11-25/basic/lifecycle`
- `https://modelcontextprotocol.io/specification/2025-11-25/basic/transports`

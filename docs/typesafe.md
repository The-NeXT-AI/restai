# Jev / TypeSafe System One

`typesafe-systemone` 是 Jev 的原生结构化决策端点适配器，由独立 Cargo feature `protocol-typesafe` 启用，也包含在 `protocols` 和 CLI 默认构建中。CLI 与嵌入式网关使用同一个 operation 执行引擎，不把 `state` / `questions` 伪装成聊天消息，也不把概率和置信度转成自然语言。

## 配置与启动

完整配置见 `src/core/examples/typesafe.toml`：

```toml
[[routes]]
path = "/v1/systemone"
client_protocol = "typesafe-systemone"
upstream_protocol = "typesafe-systemone"
upstream_url = "https://api.typesafe.ai/v1/systemone"
upstream_model = "jev-latest"
api_key_env = "TYPESAFE_API_KEY"
```

```sh
# 只编入 Jev，不需要聊天协议或 JavaScript
cargo run --locked --no-default-features --features protocol-typesafe -- \
  --config src/core/examples/typesafe.toml --check
export TYPESAFE_API_KEY='你的 TypeSafe Key'
cargo run --locked --no-default-features --features protocol-typesafe -- \
  --config src/core/examples/typesafe.toml
```

`jev-latest` 是模型别名，不是固定版本保证；可改为账户实际可用的模型。`upstream_url` 是固定完整 endpoint。沿用 operation 路由约束：必须有 `upstream_model`；请求的 `model` 会被绑定为它，省略时插入；不同固定模型可配置到不同入口。不能使用聊天 `routes.models` 简写、fallback、filters 或 `stream` 配置覆盖。

```sh
curl --fail-with-body http://127.0.0.1:8080/v1/systemone \
  -H 'Content-Type: application/json' \
  -d '{"model":"jev-latest","state":"Please refund the duplicate charge.","questions":{"billing":{"type":"noul","instructions":"Is this about billing?"},"team":{"type":"choice","criteria":{"billing":"Payments","support":"Technical issues"}},"urgency":{"type":"score","criteria":["Low","High"]}}}'
```

上述是服务端共享 Key 配置。如启用 `gateway_api_key_env = "RESTAI_API_KEY"`，客户端另加 `Authorization: Bearer <网关 Key>`；此模式的上游使用服务端 `TYPESAFE_API_KEY`。客户端自带 Key 使用下方显式 BYOK 配置，不会自动转发。

## 客户端 BYOK

已支持每次请求携带客户端自己的 TypeSafe Key。完整双 Key 配置见 `src/core/examples/typesafe-byok.toml`：服务端只需要网关认证 Key，不需要 `TYPESAFE_API_KEY`。

```toml
[observability]
enabled = true
usage = true
# 可选持久出口；也可使用嵌入式 ReportQueue。
report_file = "typesafe-byok-requests.jsonl"

[byok]
header = "x-restai-upstream-key"

[[routes]]
path = "/v1/systemone"
client_protocol = "typesafe-systemone"
upstream_protocol = "typesafe-systemone"
upstream_url = "https://api.typesafe.ai/v1/systemone"
upstream_model = "jev-latest"
# 渠道开关：此渠道使用调用方 Key；不能设置 api_key_env，
# 缺客户端 Key 时返回 401，不回退共享 Key。
byok = true
```

启动与调用（网关进程和客户端可以在不同主机）：

```sh
# 网关进程
export RESTAI_GATEWAY_KEY='独立网关访问 Key'
cargo run --locked -- --config src/core/examples/typesafe-byok.toml

# 客户端环境；此 Key 不必存在于网关服务的环境变量中
export TYPESAFE_API_KEY='客户端自己的 TypeSafe Key'
curl --fail-with-body http://127.0.0.1:8080/v1/systemone \
  -H "Authorization: Bearer $RESTAI_GATEWAY_KEY" \
  -H "X-Restai-Upstream-Key: $TYPESAFE_API_KEY" \
  -H 'Content-Type: application/json' \
  -d '{"state":"Please refund the duplicate charge.","questions":{"billing":{"type":"noul","instructions":"Is this about billing?"}}}'
```

- `Authorization` 用于独立网关认证，`X-Restai-Upstream-Key` 是原始 TypeSafe Key。网关按当前请求重新构造上游 `Authorization: Bearer ...`；不把入口凭据头或网关 Key 原样转给供应商。
- 沿用既有四种 BYOK header 配置。使用单 `authorization` 携带上游 Key 时不能同时占用它做网关认证；公开部署推荐双 Key 并由反向代理提供下游 HTTPS。
- Key 只保留在当前请求及其上游认证头中，不存入路由快照、插件 context、报告或日志；并发请求、配置重载和缺失 Key 不复用其他请求的凭据。缺失、重复、空白、逗号拼接或超长 Key 在读取请求体前返回 401。上游错误诊断遮蔽该请求的原始 Key，不自动重试。
- BYOK 的 JSON、multipart 图片和两个 opt-in 头复用同一个原生端点。Jev 仍绑定固定 `upstream_model`，不开放聊天模型 fallback 或跨供应商转换。
- 启用观测后，在请求超时、响应字节上限和共享预算内读取完整原生响应，保留原始响应字节；大响应的用量解析走有界 JSON offload。未启用观测的共享 Key 模式保持原有透传路径。
- 只信任上游响应顶层 `usage.input_tokens` / `usage.output_tokens` 的非负整数，重复字段（包括 Unicode 转义别名）、非整数、负数和总数溢出不构成有效用量。缺失用量、响应截断、读取失败等不产生完整用量或金额；可选用量解析失败不破坏已完整读取的原生响应。
- 报告包含 `byok=true`、token 数和 `usage_complete`。可按 `typesafe-systemone` + **配置中的实际请求模型**添加 `[[byok.prices]]`；使用既有精确十进制定价计算显示估算，不按可变响应别名自动定价。无价格时金额为 `null`，不是零。示例不猜测实时官方价格。
- 配置价格和 Key 不跨请求修改：重载仅影响新请求。完整上游响应的用量与下游交付独立；上游响应完整读取后客户端丢弃输出仍可能产生供应商费用，报告保留已知用量。读取中途取消则不捏造完整用量。
- 估算出口是 best-effort 观测，不是可靠财务账本；不代扣平台余额，仍不允许 Portal / 预付费 accounting，也不提供 Jev 的严格 TPM 预留证明。

JavaScript SDK 双 Key 示例：

```javascript
const client = new TypeSafeClient({
  baseURL: "http://127.0.0.1:8080",
  apiKey: process.env.RESTAI_GATEWAY_KEY,
  defaultModel: "jev-latest",
  compression: false,
  defaultHeaders: { "X-Restai-Upstream-Key": process.env.TYPESAFE_API_KEY },
});
```

费用格式和其他安全边界见 [请求级 BYOK](byok.md)。

## 支持范围

- 原生 `POST /v1/systemone` JSON：支持 string/object/array `state`，非空 `questions`；Noul、Choice、Score、Box 与结构化 instructions/criteria、内联 base64 assets、未知扩展字段不改写。问题类型及其完整 schema 由上游校验。
- 原生成功响应有界透传，保留真实响应 `model`、`answers`、`probabilities`、`confidence`、`legend`、`usage.input_tokens` / `output_tokens` 及未知扩展字段。不会将真实模型名改回客户端别名。
- 图片 multipart：第一个 part 必须名为 `request` 并包含完整 JSON，之后是名称唯一的图片 parts；只改写 JSON 内的模型，不增加无效的 `model` part，不重新编码图片字节。asset 引用与图片格式由 TypeSafe 校验。
- 只针对本适配器转发两个官方 opt-in 头：`TypeSafe-Danger-Zone-Images: true`、`TypeSafe-Danger-Zone-Long-Context: true`。必须显式发送且只有一个 `true` 值；网关不会自动打开。其他客户端自定义头、Cookie、Authorization 不透传。
- 沿用 admission、请求/响应字节上限、共享 buffer 预算、超时、连接池、取消与生命周期。示例请求上限为 32 MiB；默认网关限制可能更小，上游仍执行自己的大小和上下文限制。
- 上游错误保留 HTTP 状态（包括 422、429、529）和 `Retry-After`；有界提取 `detail` 字符串、`detail.message` 或首个校验错误的 `msg`，经过既有凭据脱敏后返回 `{"detail":"..."}`。不透传 validation `input`、原始 state 或任意 metadata；读取超时、过大、压缩或非 JSON 错误回退为 HTTP 状态说明。网关不自动重放请求。

## SDK 与嵌入式接入

JavaScript SDK 必须关闭请求压缩（其较新 Node 运行时可能默认使用 zstd）：

```javascript
import { TypeSafeClient, noul } from "@typesafe-ai/sdk";

const client = new TypeSafeClient({
  baseURL: "http://127.0.0.1:8080",
  apiKey: process.env.RESTAI_API_KEY ?? "local-loopback",
  defaultModel: "jev-latest",
  compression: false,
});
const result = await client.systemOne({
  state: "Please refund the duplicate charge.",
  questions: { billing: noul("Is this about billing?") },
});
console.log(result.answers.billing.noul);
```

Jev-only 嵌入式依赖可使用 `restai-embed` 的 `protocol-typesafe` feature；用 `GatewayConfig::from_toml` 读取同一配置，再传入 `Registry::builtins()`、宿主选择的 `AuthPolicy` 和 `SecretProvider`。HostManaged 模式仍要求宿主先认证请求。

## 明确限制

- 没有到 OpenAI / Anthropic / Gemini 聊天协议的转换；不支持生成文本、SSE 或 `stream: true`。客户端 transport-free chat `Session` 不支持这个 operation。
- 不支持压缩请求，SDK 必须关闭 gzip/zstd。不是 TypeSafe 全 API 的透明反向代理。
- `/v1/models` 仍是网关已有的 OpenAI 格式配置目录，不查询 TypeSafe，也不返回其原生 `{ "models": [...] }` 格式；TypeSafe SDK 的 `listModels()` 尚未适配。可在 TypeSafe 官方服务查询实际模型，然后配置固定入口。
- 支持此 operation 的 BYOK 和可选 token 费用估算，但不支持预付财务计量、TPM token 配额或聊天计费 filters；这些配置仍失败关闭。原生 usage 观测不等于严格请求上界证明或供应商财务结算。

## 离线验证

```sh
cargo test --locked -p restai-kernel --no-default-features --features protocol-typesafe --test typesafe --test operation_conformance
cargo test --locked -p restai-embed --no-default-features --features protocol-typesafe --test typesafe
cargo test --locked -p restai --no-default-features --features protocol-typesafe --test typesafe
```

测试使用官方格式的独立请求/响应样例和 localhost mock，不需要真实 Key、不调用付费 API；不宣称完成真实 TypeSafe 联调或模型效果验证。

官方参考：
- https://docs.typesafe.ai/introduction
- https://docs.typesafe.ai/introduction/quickstart
- https://docs.typesafe.ai/api/system-one
- https://docs.typesafe.ai/api/errors
- https://api.typesafe.ai/openapi.json
- https://docs.typesafe.ai/sdk/javascript/api/interfaces/TypeSafeClientConfig

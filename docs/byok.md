# 请求级 BYOK：用户 Key、协议转换与费用记录

BYOK 是**上游渠道级开关**：直接入口路由（`routes[].byok`）或模型路由的 deployment（`routing.deployments[].byok`）各自声明该渠道是否使用调用方 Key。每次请求携带**目标上游服务商**的 API Key；网关转换协议并使用该 Key 请求命中的渠道，从上游 JSON/SSE 提取用量，按本地配置价格生成费用估算。供应商向用户自己的服务商账户计费；网关不代扣这笔费用，也不托管用户 Key。

同一个入口 path 下可以混布渠道：deployment A 设 `byok = true`（用户 Key），deployment B 保留 `api_key_env`（网关静态 Key）。带 Key 的请求可进入 BYOK 渠道；不带 Key 的请求只会在静态渠道中选择，渠道选择仍遵循配置的加权/优先级策略与手动通道。

## 最小示例

配置见 `src/core/examples/byok.toml`，替换 `your-anthropic-model` 和示例价格后运行：

```sh
cargo run --locked -- --config src/core/examples/byok.toml --check
cargo run --locked -- --config src/core/examples/byok.toml
# PROVIDER_KEY 必须是 Anthropic 可用的 Key；入口的 OpenAI JSON 格式不改变 Key 的归属。
curl http://127.0.0.1:8080/v1/chat/completions \
  -H "Authorization: Bearer $PROVIDER_KEY" \
  -H 'Content-Type: application/json' \
  -d '{"model":"client-alias","messages":[{"role":"user","content":"hello"}],"max_tokens":64,"stream":true}'
```

`--check` 不读取用户/供应商 Key、不访问上游，也不创建记录文件。该示例把 OpenAI 请求转换为 Anthropic 请求，将 Bearer 中的 Key 转为上游 `x-api-key`；不会把客户端 Cookie、其他凭据头或任意请求头一起转发。

## OpenRouter 客户端示例

[OpenRouter BYOK 示例](openrouter-byok.md) 提供配套网关配置和零依赖 Python 客户端：`Authorization` 用于网关认证，`X-Restai-Upstream-Key` 携带客户端自己的 OpenRouter Key；以非流式 JSON 请求 OpenRouter，模型 ID 由客户端指定。

## 配置与凭据边界

```toml
[byok]
header = "authorization"

[[routes]]
path = "/v1/chat/completions"
client_protocol = "openai"
upstream_protocol = "anthropic"
upstream_url = "https://api.anthropic.com/v1/messages"
byok = true          # 直接渠道使用调用方 Key
```

模型路由的 deployment 模式：

```toml
[[routing.deployments]]
id = "caller-keyed"
protocol = "anthropic"
url = "https://api.anthropic.com/v1/messages"
byok = true          # 该渠道使用调用方 Key，不能同时设 api_key_env

[[routing.deployments]]
id = "gateway-pool"
protocol = "anthropic"
url = "https://pool.example/v1/messages"
api_key_env = "POOL_KEY"   # 静态渠道，可与 BYOK 渠道同 path 混布
```

- 默认关闭；`byok = true` 标在**渠道**上。`[byok]` 段配置凭据头与价格表，实例内必须至少有一个渠道开启 BYOK；开启的渠道不能设置 `api_key_env`，未被任何模型路由引用的 BYOK deployment 拒绝启动。
- 直接入口路由是唯一渠道时缺 Key 直接返回 401，不使用其他请求的 Key 或服务端共享 Key 回退。配置了模型路由的 path 不能在入口路由上设 `byok`，要设在各 deployment 上；缺 Key 请求只会在静态渠道中选择，候选因此耗尽时返回 401 `invalid_byok_key`。选中静态渠道时绝不消费请求中的用户 Key；报告的 `byok` 字段反映**实际选中渠道**是否使用调用方 Key。
- 模型路由按模型名精确匹配；`model = "*"` 的规则是该 path 的**兜底渠道**，接收所有未显式列出的模型（例如有限的服务端模型走静态渠道、其余任意模型走 BYOK 渠道）。每个 path 至多一条 `*` 规则；显式规则优先于兜底规则；兜底命中时上游请求保留客户端原始模型名，`*` 不会出现在 `/v1/models` 目录中。
- `header` 支持 `authorization`、`x-api-key`、`x-goog-api-key`、`x-restai-upstream-key`。`authorization` 必须为 `Bearer <key>`，其他三种携带原始 Key。缺失、空值、重复、空白、逗号拼接或超过 4096 字节的 Key 拒绝，不读取请求体、不调用上游。
- 如果网关另有访问认证（旧 `gateway_api_key_env` 或本地 access），不要占用同一个 Authorization。将 `header = "x-restai-upstream-key"`，客户端以 `Authorization: Bearer <gateway-key>` 访问网关，另以 `X-Restai-Upstream-Key: <provider-key>` 提供上游凭据。两种 Key 不混用。
- 本地 access 可用于认证、路由/模型授权和限流，但 BYOK 不与**本地**预付费 accounting 同时启用。Portal 预付费自本版本起**按渠道共存**：BYOK 渠道完全跳过 Portal grant/settle（仅用量观测与费用估算），静态渠道照常走平台授信/结算；resolve 中标记 `byok` 的模型只会路由到 BYOK 渠道，未标记模型只会路由到静态渠道，不会误扣平台余额。与 Portal 并存时凭据头必须使用 `x-restai-upstream-key`。本地 access accounting 的互斥仍是实例级的。
- 上游必须 HTTPS；本机 loopback mock 可 HTTP。**同一模型规则内的 BYOK 候选渠道必须同 origin**（scheme+host+port）；同一 path 的不同显式模型规则可以使用不同供应商，`*` 规则的 BYOK 候选同样必须同源。Key 在请求插件运行之前，绑定到客户端原始模型规则的 origin；最终发送（含流式、工具每轮和计数）再次校验，不允许插件或通道切换把 Key 发往其他 origin。静态渠道可以使用其他 origin，但绝不接收用户 Key。
- 客户端可额外提供 `X-Restai-Upstream-Origin: https://api.provider.example`，显式声明该 Key 授权的供应商 origin。重复、非 origin URL 或与模型渠道不匹配时拒绝；该头不转发上游。未提供时按原始请求规则绑定，因此兼容既有客户端。
- BYOK 不跳过模型 allowlist、租户执行并发和 Token 配额；Portal 只跳过资金预留与结算。推理、Server Tools 和计数均检查实际渠道与 Portal 模型付费模式是否一致。计数不消耗推理 RPM/TPM，但需要对应的模型、路由和凭据资格。
- BYOK 上游 429 原样保留状态与 `Retry-After`，不触发 deployment 共享熔断，也不自动重试；凭据级限流由供应商执行，网关不缓存原始 Key 或新增无界凭据状态。静态渠道 429 仍沿用共享熔断。
- 默认仍只监听 loopback。BYOK 不等于网关访问控制；公开部署需要独立网关认证或受保护的外部认证边界，下游 TLS 由反向代理终止。
- 原始 Key 仅存在于当前请求生命周期及该请求的上游认证头，不放入配置快照、插件 context、报告或日志；不提供内存清零/硬件密钥保险箱保证。

## 用量和费用记录

必须启用 `observability.enabled = true` 与 `observability.usage = true`。CLI 设置 `observability.report_file` 输出 JSONL；embed 使用同一 `GatewayConfig.byok` 和 `Observer::on_report` / `ReportQueue`，也可配置绝对路径的记录文件。未配置记录出口时仅有聚合指标，不会自动创建账本。

价格项按**供应商 origin + 实际上游协议 + 实际请求模型**精确匹配，不使用客户端 alias、可变响应插件输出或 `metering_model` 计价别名。同一协议配置多个 BYOK origin 时，每个价格项必须显式指定 `origin`；单一 origin 的旧配置可以省略，保留原来的价格匹配方式。origin 不含路径、query 或凭据，默认端口与尾部 `/` 会规范化；规范化后重复价格拒绝：

```toml
[[byok.prices]]
protocol = "anthropic"
origin = "https://api.anthropic.com"
model = "your-anthropic-model"
[byok.prices.pricing]
currency = "USD"
input_per_million = "3"
output_per_million = "15"
cached_input_per_million = "0.3"
cache_creation_per_million = "3.75"
```

Rust SDK 手写 `ByokPrice` struct literal 时，新字段需填写 `origin: None`（旧单供应商语义）或 `Some("https://api.provider.example".into())`；TOML/JSON 的单 origin 旧配置不需要增加字段。

价格均为每百万 Token 的十进制字符串；示例不是实时官方报价。计算复用 kernel 整数定点计价，区分普通输入、缓存读取、缓存创建和输出；未指定缓存价格时沿用输入单价。配置与价格重载仅影响新请求。

报告包含已有 request/model/tenant 字段，以及：

```json
{"byok":true,"input_tokens":100,"output_tokens":20,"cached_input_tokens":0,"cache_creation_input_tokens":0,"usage_complete":true,"estimated_cost":"0.0006","cost_currency":"USD"}
```

只有完整、有效用量与匹配价格都存在时才输出金额。缺失价格/用量、截断、异常流或无法计算时 `estimated_cost` / `cost_currency` 为 `null`，不当作零费用。BYOK 的 SSE 走可信解码和终止校验；OpenAI SSE 自动要求上游返回 usage，同时保持客户端原有的 usage 可见性。使用配置中的请求模型，不声称自动识别供应商实际结算模型、折扣、税费或全部工具/模态费用。

普通客户端函数工具与跨协议 JSON/SSE 复用既有能力；Server Tools 的所有模型轮次复用同一请求 Key，MCP 服务仍只使用其独立配置的工具凭据，并聚合模型轮次用量。独立 operation 中已支持 [Jev / TypeSafe System One](typesafe.md#客户端-byok) 的 JSON / multipart、请求级 Key、原生 token 用量和可选价格估算；其他图片/音频/视频等 operation endpoint 仍不开放 BYOK Token 价格估算；原生 provider 扩展可能另有无法由 Token 价目表覆盖的费用。

文件出口及 ReportQueue 是**有界、非阻塞、best-effort 观测记录**，队列满会丢弃并计数，不是 fsync 资金账本或供应商发票。需要可靠财务归档的宿主应显式建设持久化出口，不能将显示估算当作已结算账单。

## 上游错误诊断

上游非 2xx 响应不再统一隐藏为 `upstream or gateway failure`。网关保留 4xx/5xx 与 `Retry-After`，从有界 JSON 响应中提取 `error.message`、字符串 `error` 或顶层 `message`，按客户端协议生成错误 envelope。例如 OpenRouter 的余额/模型权限错误会保留其可读说明。

错误体读取最多 16 KiB、200 ms（同时服从响应及共享体积预算）；可见消息最多 2048 UTF-8 字节，加截断标记。BYOK Key、静态上游 Key、网关 Key 及常见 Bearer/API Key 形式会被遮蔽；不复制任意 metadata、raw、请求内容或 HTML。错误体过大、压缩、格式错误或读取失败时，返回 `upstream returned HTTP <status>`，不将原有 401/402/429 等状态改成读取错误，也不自动重试。该诊断不是对任意上游自由文本的完整隐私分类保证。

## 安全回归

`src/embed/tests/byok_security.rs` 覆盖混合渠道计数凭据、直接入口授权/并发/Token 配额、local access 模型路由、Portal 工具付费模式、跨 Key 429、插件跨 origin 改写、显式供应商绑定和分供应商价格。`config::catalog` 单元测试验证同供应商多模型的独立 URL、模型和授权身份，以及目录重排后的稳定 deployment ID。

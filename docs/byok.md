# 请求级 BYOK：用户 Key、协议转换与费用记录

BYOK 显式作用于指定入口路由。每次请求携带**目标上游服务商**的 API Key；网关转换协议并使用该 Key 请求固定上游，从上游 JSON/SSE 提取用量，按本地配置价格生成费用估算。供应商向用户自己的服务商账户计费；网关不代扣这笔费用，也不托管用户 Key。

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

## 配置与凭据边界

```toml
[byok]
routes = ["/v1/chat/completions"]
header = "authorization"
```

- 默认关闭；只有列出的入口路由启用。BYOK 路由不能设置 `api_key_env`，缺 Key 时直接返回 401，不使用其他请求的 Key 或服务端共享 Key 回退。
- `header` 支持 `authorization`、`x-api-key`、`x-goog-api-key`、`x-restai-upstream-key`。`authorization` 必须为 `Bearer <key>`，其他三种携带原始 Key。缺失、空值、重复、空白、逗号拼接或超过 4096 字节的 Key 拒绝，不读取请求体、不调用上游。
- 如果网关另有访问认证（旧 `gateway_api_key_env` 或本地 access），不要占用同一个 Authorization。将 `header = "x-restai-upstream-key"`，客户端以 `Authorization: Bearer <gateway-key>` 访问网关，另以 `X-Restai-Upstream-Key: <provider-key>` 提供上游凭据。两种 Key 不混用。
- 本地 access 可用于认证、路由/模型授权和限流，但 BYOK 不与 Portal / 本地预付费 accounting 同时启用，避免误扣平台余额。此限制是实例级的。
- 上游必须 HTTPS；本机 loopback mock 可 HTTP。模型路由的所有 BYOK deployment 必须与入口上游使用相同协议、相同 origin，且无静态 Key；不把用户 Key 自动转发到其他供应商/域名。
- 默认仍只监听 loopback。BYOK 不等于网关访问控制；公开部署需要独立网关认证或受保护的外部认证边界，下游 TLS 由反向代理终止。
- 原始 Key 仅存在于当前请求生命周期及该请求的上游认证头，不放入配置快照、插件 context、报告或日志；不提供内存清零/硬件密钥保险箱保证。

## 用量和费用记录

必须启用 `observability.enabled = true` 与 `observability.usage = true`。CLI 设置 `observability.report_file` 输出 JSONL；embed 使用同一 `GatewayConfig.byok` 和 `Observer::on_report` / `ReportQueue`，也可配置绝对路径的记录文件。未配置记录出口时仅有聚合指标，不会自动创建账本。

价格项按**实际上游协议 + 实际请求模型**精确匹配，不使用客户端 alias、可变响应插件输出或 `metering_model` 计价别名：

```toml
[[byok.prices]]
protocol = "anthropic"
model = "your-anthropic-model"
[byok.prices.pricing]
currency = "USD"
input_per_million = "3"
output_per_million = "15"
cached_input_per_million = "0.3"
cache_creation_per_million = "3.75"
```

价格均为每百万 Token 的十进制字符串；示例不是实时官方报价。计算复用 kernel 整数定点计价，区分普通输入、缓存读取、缓存创建和输出；未指定缓存价格时沿用输入单价。配置与价格重载仅影响新请求。

报告包含已有 request/model/tenant 字段，以及：

```json
{"byok":true,"input_tokens":100,"output_tokens":20,"cached_input_tokens":0,"cache_creation_input_tokens":0,"usage_complete":true,"estimated_cost":"0.0006","cost_currency":"USD"}
```

只有完整、有效用量与匹配价格都存在时才输出金额。缺失价格/用量、截断、异常流或无法计算时 `estimated_cost` / `cost_currency` 为 `null`，不当作零费用。BYOK 的 SSE 走可信解码和终止校验；OpenAI SSE 自动要求上游返回 usage，同时保持客户端原有的 usage 可见性。使用配置中的请求模型，不声称自动识别供应商实际结算模型、折扣、税费或全部工具/模态费用。

普通客户端函数工具与跨协议 JSON/SSE 复用既有能力；Server Tools 的所有模型轮次复用同一请求 Key，MCP 服务仍只使用其独立配置的工具凭据，并聚合模型轮次用量。当前 BYOK 不开放图片/音频/视频等独立 operation endpoint 的 Token 价格估算；原生 provider 扩展可能另有无法由 Token 价目表覆盖的费用。

文件出口及 ReportQueue 是**有界、非阻塞、best-effort 观测记录**，队列满会丢弃并计数，不是 fsync 资金账本或供应商发票。需要可靠财务归档的宿主应显式建设持久化出口，不能将显示估算当作已结算账单。

# 简化的多 Provider、多模型配置与模型发现

## 推荐配置

Provider 统一声明上游协议、完整 API endpoint 和密钥引用；入口只声明客户端协议与允许的模型列表。多个入口、多个模型复用同一 Provider，不必为每个模型重复写上游 URL 和 Key。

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

`modela` / `modelb` 为占位名称，需替换为账户可用的实际上游模型。完整多 Provider、多协议示例见 `src/core/examples/providers.toml`；根目录 `restai.toml` 已改用简写。

客户端请求：

```sh
curl http://127.0.0.1:8080/v1/chat/completions \
  -H 'Content-Type: application/json' \
  -d '{"model":"provider/modela","messages":[{"role":"user","content":"hello"}],"max_tokens":128}'
```

如配置网关 Key，再添加 `Authorization: Bearer <gateway-key>`（与 Provider Key 分离）。网关 Key 的呈现同样遵循入口协议方言：Gemini 入口另接受 `x-goog-api-key`、Anthropic 入口接受 `x-api-key`，显式 Authorization 优先，重复/歧义头失败关闭。

## 展开规则和兼容性

- `models` 中每个字符串是公开模型 ID，按**第一个 `/`** 拆分为 Provider 名和实际上游模型；`provider/org/model` 会发送上游模型 `org/model`。
- Provider 名要求唯一，长度 1–128，仅允许 ASCII 字母、数字、`_`、`-`、`.`；模型引用不能为空、不得重复、最长 256 字节。引用不存在的 Provider、未知配置字段均报错。
- 简写入口的 `models` 不得与 `upstream_protocol`、`upstream_url`、`upstream_model`、`api_key_env` 混用；`filters`、`stream` 等既有字段仍可使用。
- 配置反序列化时展开成既有的 `Route`、`routing.deployments` 和 `routing.models`。Provider Key 在 prepare 时按原规则解析，模型选择阶段不查 Provider 表，没有新增逐 token 工作。
- 同一 Provider/模型在多个入口复用一个 deployment ID；ID 由公开引用确定，不受模型顺序变化影响。重载不会因为重排列表而重置该 deployment 的状态。
- 自动生成的 `metering_model` 为完整公开 ID（如 `provider/modela`），用作本地 access / Portal 的模型授权和价目表身份，避免不同供应商同名模型混价。BYOK 价格仍按既有规则使用实际协议和实际上游模型，不使用这个别名。
- 旧的固定上游配置、显式 `routing.deployments/models/quotas` 和 Rust `Config/Route/GatewayConfig` 字段均保留。简写与显式模型规则可共存，但同一路径下公开模型名冲突会拒绝配置。
- 每个简写模型指向一个上游；如需自定义公开别名、多候选加权、主备、独立/共享配额、定制计价身份，继续使用 `routing` 高级配置。简写不改变已发送推理请求不自动重放的规则。
- 简写入口要求客户端在 JSON 中选择模型（例如 OpenAI / Anthropic）。Gemini 原生客户端从固定 URL 选择模型，仍应使用显式路由，不能直接套用带 Provider 前缀的模型列表。Gemini 作为简写的**上游 Provider**已支持。
- 简写沿用聊天模型路由能力边界；图片/音频/视频等独立 operation 路由继续用固定模型配置，不自动加入聊天 fallback。
- 配置修改后必须显式 `-s reload`。新增 Key 环境变量必须已经存在于服务进程环境，否则需要重启注入；重载失败保留原配置和模型列表。

使用简写后客户端必须发送完整的公开 ID，不再接受任意占位别名。根目录示例的公开 ID 是 `anthropic/claude-sonnet-4-5`；旧配置文件的行为不变。

## Gemini / URL 模型

Gemini 的实际模型位于 URL，不应写入 `upstream_model`。Provider URL 使用路径占位符：

```toml
[[providers]]
name = "gemini"
upstream_protocol = "gemini"
upstream_url = "https://generativelanguage.googleapis.com/v1beta/models/{model}:generateContent"
api_key_env = "GEMINI_API_KEY"
```

占位符只能出现在 URL 路径中且只能出现一次，模型按路径段进行百分号编码，不能通过模型字符串修改 origin、query 或 fragment。Gemini Provider 缺少占位符会报错，不会把多个公开模型静默映射到同一个实际模型。

## GET /v1/models

CLI 和嵌入式网关都提供同一实现，不需要额外配置 route。返回网关已配置的公开模型，不向供应商查询、探测或同步模型目录。

```sh
curl http://127.0.0.1:8080/v1/models
# 网关开启认证时：
curl http://127.0.0.1:8080/v1/models -H 'Authorization: Bearer <gateway-key>'
```

```json
{
  "object": "list",
  "data": [
    {"id": "provider/modela", "object": "model", "created": 0, "owned_by": "provider"},
    {"id": "provider/modelb", "object": "model", "created": 0, "owned_by": "provider"}
  ]
}
```

- 模型 ID 去重并排序，来自所有入口的显式模型规则。没有模型规则的旧入口仅在能够确定固定模型时列出该模型，不臆造任意透传入口支持的模型。
- `owned_by` 使用公开 ID 的 Provider 前缀；无前缀时是 `restai`。这是网关命名空间，不代表上游认证的组织身份。`created = 0` 表示没有供应商模型创建时间信息。
- 开启旧单 Key 认证时要求相同网关 Bearer Key；本地 access / Portal 模式会按调用者的推理路由 allowlist 和实际授权/计价身份过滤，至少有一个可授权候选才列出该公开模型。不需要单独允许 `/v1/models`。
- 嵌入式 `HostManaged` 认证仍由宿主负责；必须把模型发现入口放在同一认证中间件保护下。BYOK discovery 不要求上游 Key，访问控制仍由网关/宿主管理。
- 不读取请求体、不执行模型、不预留推理费用或消费推理 RPM/TPM；本地 access 的边缘准入仍生效。Portal 冷 Key 可能需要原有的中心认证查询，但不会申请推理资金 grant。
- 不根据暂时熔断/容量/余额判断模型是否显示；列表是配置与权限视图，不是供应商可用性保证。
- 响应受 `max_response_bytes` 和实例共享 `max_buffered_body_bytes` 限制；输出数据仍持有字节预算，直至消费或释放。响应带 `Cache-Control: no-store` 和 `x-request-id`，不返回 endpoint、密钥引用或凭据。
- 目前只实现模型列表；非 GET 返回 405（`Allow: GET`），未实现模型删除、远程目录同步或 `/v1/models/{id}` 详情。
- `/v1/models` 是保留路径，不能作为普通入口或 metrics 路径。

## 嵌入式接入

```rust
let config = restai_embed::GatewayConfig::from_toml(text)?;
let gateway = restai_embed::EmbeddedGateway::builder(config)
    .auth(restai_embed::AuthPolicy::HostManaged)
    .registry(restai_embed::plugin::Registry::builtins())
    .build()
    .await?;
```

`from_toml` 与 CLI 使用相同展开器；与现有 `From<Config>` 一样不把 CLI listener 或网关 Key 字段当作 embed 认证策略。宿主必须显式选择认证；Server Tools 仍经 builder 注册。

## Token 计数

相同公开模型可通过各协议 count tokens 入口查询；开源模型使用 `[[token_counting.tokenizers]]` 绑定本地文件和 chat template。见 [Token 计数](token-counting.md)。

## Portal 下发的 provider / model（portal_models）

入口路由可声明 `portal_models = true`，把模型面交给 Portal 目录下发（见 portal-billing.md「供应商目录下发」）。此类入口只允许 `path` 与 `client_protocol`，不得声明 `models`、上游字段或密钥引用；Gemini 客户端协议不支持（URL 选模型）。目录变化由网关自动拉取并热换代，无需修改 TOML。

```toml
[[routes]]
path = "/v1/chat/completions"
client_protocol = "openai"
portal_models = true
```

目录模型现在支持 `routing`：多上游调度、权重/熔断参数和可选粘性绑定。协议、计费边界及管理面待补项见 [Portal 路由控制面](portal-routing-control-plane.md)。

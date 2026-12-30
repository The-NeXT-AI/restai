# Provider 与 Federation 统一设计

已实现第 6 节的前两阶段。第 2.1 至 2.3 节可以直接使用，旧配置无需迁移。第 2.4 节的普通 Provider 目录发现仍是提案。可用 `restai --check -c src/core/examples/provider-federation.toml` 校验[中心配置示例](../src/core/examples/provider-federation.toml)。

## 1. 决策

**每个可导入的 peer 自动成为一个 Provider。模型如何共享由 Federation 决定，哪个部署接收请求由现有路由器决定。** 对于同一个 peer，改用 HTTPS 直连、反向 WSS 或原生 TLS 只影响连接配置，模型组、授权名和计量名不变。

希望同时满足三个用法。

| 用户意图 | 写法 | 结果 |
|---|---|---|
| 按现有方式使用上游或远程网关 | 保留 `[[providers]]` 和 `routes.models` | 不增加网络请求，不改变公开模型名 |
| 指定一台内网机器 | 保留现有 `[[federation.peers]]` 和导入前缀 | 继续调用 `lab/qwen`，只走该节点 |
| 让客户端只选模型 | 给 `qwen` 显式配置多个部署，成员可以来自普通 Provider 或 peer | 内网优先、云端备用，或者按权重分配 |

同名模型不自动合并。两台机器都发布 `qwen`，并不能说明它们的版本、上下文、数据使用范围和价格相同。允许流量跨节点是管理员做出的配置决定。

## 2. 配置如何演进

### 2.1 旧配置保持原义

下面的中心配置片段可以继续使用。第一台上游是普通 HTTP API，第二台由内网边缘主动连接。独立运行时按部署环境另外配置监听和入口鉴权。

```toml
[[providers]]
name = "cloud"
upstream_protocol = "openai"
upstream_url = "https://cloud.example.com/v1/chat/completions"
api_key_env = "CLOUD_KEY"

[[routes]]
path = "/v1/chat/completions"
client_protocol = "openai"
models = ["cloud/qwen"]

[federation]
node_id = "center"

[[federation.peers]]
id = "gpu-1"
import = true
import_model_alias_prefix = "lab/"
dial_token_env = "GPU_1_FED_KEY"

[federation.peers.reverse]
token_env = "GPU_1_TUNNEL_KEY"
```

边缘按[现有配置](../README.zh-CN.md#反向联邦无公网边缘节点)设置 `node_id = "gpu-1"`，向 `center` 共享 `qwen`。中心启动后，`cloud/qwen` 是静态模型，`lab/qwen` 随目录出现。没有名为 `qwen` 的自动路由组。

### 2.2 只增加一个模型组

在上面配置末尾追加下面的片段。边缘无需升级，也无需复制 URL、密钥、池大小或模型前缀。

```toml
[[routing.deployments]]
id = "lab-qwen"
provider = "peer:gpu-1"
model = "qwen"
max_inflight = 16

[[routing.deployments]]
id = "cloud-qwen"
provider = "cloud"
model = "qwen"

[[routing.models]]
path = "/v1/chat/completions"
model = "qwen"
deployments = ["lab-qwen", "cloud-qwen"]
strategy = "priority"
retry = { enabled = false }
```

| 请求模型 | 正常 | 隧道已满或边缘离线 | GPU 已开始输出后断线 |
|---|---|---|---|
| `qwen` | GPU | 准入时选择已授权的云端候选 | 中断，绝不重放到云端 |
| `lab/qwen` | GPU | 503 | 中断 |
| `cloud/qwen` | 云端 | 云端 | 不受影响 |

表中假设两端都允许该调用，且云端健康。16 是新组里 `lab-qwen` 的并发上限。直接请求 `lab/qwen` 仍按原有规则执行，两条路径共用实际隧道容量。如果只达到组内的 16 个并发、隧道仍有空位，`qwen` 会选择云端，`lab/qwen` 仍可访问 GPU。若要让所有请求遵守组内限制，请使用下节的私有导入。

**配置云端备用意味着允许请求内容离开内网。** 只能在允许的范围内将云端加入组。边缘收到请求后才返回的 429 或 503 属于已派发失败，当前请求不会切到云端。

### 2.3 名字与选项

- `provider = "cloud"` 引用文件里声明的 Provider。`provider = "peer:gpu-1"` 引用 `import = true` 的 peer。现有 Provider 名不允许冒号，所以即使两者都叫 `gpu-1` 也无歧义。仅共享的 peer 不生成可调度来源。`peer:` 只用于配置引用，不改变公开模型名和协议。
- `model` 是**对端原始 ID**，允许 `org/qwen`。先按 `import_model_prefix` 过滤，再拼 `import_model_alias_prefix`。不允许用原始 ID 绕过过滤，不靠拆分公开名反推来源。保留旧简写仅拆第一个斜杠的规则。
- 引用式 deployment 需要 `id`、`provider`、`model`，与内联 `url`、`protocol`、`api_key_env`、`byok` 互斥。保留现有权重、并发、熔断和 quota 参数。旧的内联 deployment 继续支持。新引用默认沿用来源的授权与计量身份，首版不允许用 `metering_model` 改写 peer 身份。
- 可选的 `federation.peers[].expose_imports = false` 使导入结果只能供显式部署引用。前缀仍保留，既不列出原始别名，也不允许直接请求或通过通配路由访问。默认 `true`。中心只需要一个公开模型时，同时移除示例中的 `models = ["cloud/qwen"]`，在该入口改用新选项 `routing_only = true`。该选项只声明入口，要求存在对应显式路由规则，与固定上游、`models`、`portal_models` 互斥，未匹配返回 404。
- 引用的 Provider 或 peer 不存在、引用被导入过滤器排除、前缀冲突、重复部署 ID、重复的 `(path, model)`、新模型组占用保留前缀、与既有固定模型冲突，均在检查配置时明确报错。远程目录尚未到达不属于配置错误。旧配置既有的本地精确模型优先级不变。

普通 Provider 从配置模板解析出实际节点和模型。静态上游仍按完整 URL 与实际模型处理 `upstream_api_key_env` 和 `upstream_key_env`。peer 引用只能使用该 peer 的联邦凭据，这两项覆盖均不适用。反向连接额外使用独立的隧道凭据。

**首版范围。** 含 peer 的显式组限于 `/v1/chat/completions` 的 OpenAI JSON 和 SSE，使用固定模型、静态凭据以及 `priority`、`weighted` 或 `least_inflight`。该入口不能同时使用请求字段改写、过滤器、HTTP 策略、Server Tools 或 Portal 托管模型。组内不支持 BYOK、Portal 托管渠道、插件选择器、绑定、分层策略或开启重试。不会用联邦凭据调用计数 API，也不会把联邦请求再次路由到这类组。原有跨协议导入、纯静态组及原生 Responses 的权限范围保持原样。

**嵌入式调用。** 普通引用和 `routing_only` 可以用 `GatewayConfig::from_toml`。若写入 `expose_imports`，请用 `EmbeddedGateway::builder_from_toml(text)?` 创建 Builder，再按原方式提供 Registry、鉴权和密钥。之后用 `control.reload_toml(text).await?` 一并更新配置和可见性。省略该字段的完整 TOML 恢复默认公开。旧的 `control.reload(config)` 沿用当前可见性。原有 Rust 配置结构体没有新增必填字段，单独解析为 `Config` 或 `GatewayConfig` 时会拒绝无法保存的可见性选项，避免静默公开。

### 2.4 普通远程网关自动发现（第三阶段提案）

对端只提供标准 API 时，允许普通 Provider 主动拉取模型目录。它也适用于通过业务 API 级联的 RestAI。以下选项添加到已有的 OpenAI Chat Provider，示例中名为 `office`。

```toml
[[providers]]
name = "office"
upstream_protocol = "openai"
upstream_url = "https://office.example.com/v1/chat/completions"
api_key_env = "OFFICE_GATEWAY_KEY"

[providers.discovery]
path = "/v1/models"
include_prefixes = ["team/"]
publish = true
poll_secs = 30
max_stale_secs = 300
```

仅在已声明的 Chat 入口发布 `office/team/…`。默认不启用发现，启用后默认 `publish = false`，只检查显式引用的模型是否在目录中。新增的 `provider = "office"` 引用受发现约束。旧 `routes.models` 中手写的静态项仍为静态，优先于发现结果。发布时必须提供非空的允许范围，不按 `/v1/models` 猜测原生协议、价格或工具能力。

目录地址只能是同一 HTTPS origin 下的绝对路径，回环测试允许 HTTP。禁止重定向、跨域 URL、查询串或从响应中接受新的上游地址及凭据。目录使用该 Provider 的专用服务凭据。首版禁止发现与按模型换钥、BYOK 混用，以免目录权限与调用权限不一致。

## 3. 内部模型

[配置预处理](../src/gateway_runtime/src/config/simplified.rs) 展开普通 Provider，并把 peer 引用保存为仅在配置内部使用的逻辑地址和计量身份。[Sources](../src/gateway_runtime/src/gateway/engine/federation.rs) 先准备每个 peer 的凭据和传输句柄。[PreparedRouting](../src/gateway_runtime/src/governance/routing/execution.rs) 编译组后，[请求引擎](../src/gateway_runtime/src/gateway/engine/mod.rs) 将部署绑定到对应句柄，按本地候选构造导出表。旧别名继续按单一来源解析，与显式组共用目录、连接池和发送前复核。

```mermaid
flowchart TD
    A["旧 Provider、固定路由、内联部署"] --> P["来源表"]
    B["联邦导入与反向连接"] --> P
    B --> X["独立的共享授权表"]
    P --> S["静态部署与动态目录快照"]
    S --> L["按身份过滤的模型列表"]
    S --> R["解析公开模型和候选"]
    X -->|"仅联邦入站"| R
    R --> D["现有调度和准入"]
    D --> H["普通 HTTP 或联邦 HTTPS"]
    D --> W["反向 TLS 或 WSS 内的 HTTP/2 流"]
```

| 对象 | 保存什么 | 生命周期 |
|---|---|---|
| Provider | 类型化来源 ID、目录来源、凭据引用、协议及传输句柄 | 配置代 |
| CatalogSnapshot | 原始 ID、公开别名、能力、字段规则、ETag、有效期与隧道会话代号 | 每个来源独立原子替换 |
| Deployment | 稳定 ID、来源、原始模型、授权和计量身份、调度参数 | 配置代，状态按现有 StateBank 规则复用 |
| ModelRoute | 入口、公开模型、部署 ID 列表和策略 | 配置代 |
| ExportGrant | 哪个调用方可以使用哪些本地模型及候选、使用哪个服务身份 | 配置代，调用时复核 |

**区分四个名字。** 示例中客户端请求 `qwen`，调度器选中 `lab-qwen`，本地按 `lab/qwen` 做候选授权和计量，对端收到 `qwen`。切换到云端时本地身份为 `cloud/qwen`。日志分别记录这四项，禁止用相同的公开名覆盖部署归属。客户端协议响应的模型名继续遵循原有适配器行为。

**区分静态部署与动态目录。** 显式组的成员在启动时编译为固定引用，目录变化只改变引用是否可用及其模型元数据。原有前缀导入使用共享的 peer 路由模板和快照中的模型信息，解析成单候选，保留其原有并发、限流及错误行为。不要给每条远程模型创建连接池、全局部署状态或独立后台任务。联邦目录和显式部署不设固定数量上限。目录收发遵循各端的 `max_response_bytes`，容量规划需考虑编译和刷新时的内存占用。

配置编译器把旧的 `simple.*` 部署、显式 URL 部署和新引用都映射到同一类候选。候选保存来源的类型和句柄，发送时不再解析字符串。以第 2 节为例，`lab-qwen` 直接在 `gpu-1` 的快照中查原始 ID `qwen`，不再把 `lab/qwen` 交回公开入口递归路由。即使旧本地别名恰好遮住远端别名，引用也不会错发给本地。

## 4. 调度与授权

### 4.1 查找顺序

1. 按现有入口及身份认证，保留退休模型、请求字段和协议校验。联邦内部请求必须先验证 peer 凭据，且只能在该 peer 的导出集合内选择。
2. 业务请求先查本地精确模型和显式组，再查已保留的动态前缀，最后按原配置处理通配或固定路由。已命中前缀但模型未知、已撤销或离线时直接返回，禁止回落到其他供应商。保留现有跨协议入口及仅导入时合成 Chat 入口的行为。
3. 解析出候选后，分别判断身份是否有权使用、目录是否包含该模型、协议是否可服务、连接是否可用。未经授权的候选不进入插件或调度结果。目录列表和推理调用共用授权函数，调用时重新验证。列目录不占推理额度，不同步访问远程。若只允许 `lab/qwen`，该调用者可通过新组使用 GPU，但 GPU 离线时不能借组名访问 `cloud/qwen`。仅允许 `qwen` 不会自动授予两个成员的权限。
4. 对明确配置的组复用 `weighted`、`priority`、`least_inflight` 和现有准入逻辑。前两种按已授权且可用的集合计算顺序或权重。`least_inflight` 衡量当前网关观测到的并发，不代表边缘 GPU 的总负载。旧静态组保留原算法。
5. 选中后才应用对应来源的字段规则、模型改写、协议转换、凭据和计量身份。发送前复核目录授权版本与反向会话。禁止使用已撤销的记录或把旧请求移到重连后的新会话。

### 4.2 何时可以换节点

混合组准入时调用 [CenterPeer::pick](../src/gateway_runtime/src/gateway/engine/federation_tunnel.rs) 预留实际的 HTTP/2 流，发送时消费该许可。旧别名仍在完成鉴权后取流。

```text
候选通过授权和目录检查
  → 部署与共享额度准入
  → 预留 origin 和反向流许可（若有）
  → 完成请求准备和计费绑定
  → 复核授权与会话，标记已发送，交给传输层
  → 响应体结束、取消或错误时释放许可
```

- 复用 [admit 的 origin 回调](../src/gateway_runtime/src/governance/routing/execution.rs)，返回包含发送句柄、会话代号和许可的对象。预留失败时归还已获得的可释放资源，继续下一个候选。不要在发送时再次选连接。各组、旧别名及同一 peer 的不同模型共享同一个真实隧道池。
- 仅在**发送前且尚未绑定不可转移的计费凭证**时尝试其他候选。已绑定后校验失败走原失败结算路径。实际发送、超时且状态不明、收到上游拒绝或已输出 SSE 后都不自动切换。新混合组显式禁用发送后重试，不能被全局 429 重试设置重新打开。旧静态路由的现有重试规则不变。
- 入口按客户身份记账，边缘按自己的服务身份记账。遵守各自现有的冻结、派发、结算和异常处理语义。一个网关内不为未选中的候选重复冻结。两端账本可能分别产生成本记录，汇总时按网关角色区分。

### 4.3 目录与错误

沿用现有 ETag 和轮询机制。单次请求持有来自同一配置代的快照，同一来源只读一次，发送前另查最新的撤销状态。304 只续期，新的 200 先完整校验再原子替换。超时和 5xx 沿用未过期快照；401/403 立即清空。反向控制连接断开立即失效，旧会话迟到的刷新结果不得回写。单条数据连接断开只减少容量。

| 情况 | 直接请求导入别名 | 显式组 |
|---|---|---|
| 有效目录缺少该模型 | 404 | 跳过该成员 |
| 无有效快照、会话离线或池满 | 503 | 在准入阶段尝试其他已授权候选 |
| 未通过授权 | 保留原 401/403 或隐藏规则 | 不得通过切换绕过权限 |
| 所有已授权候选均不可用 | 503 | 503，保留已有明确限流错误 |
| 已派发后失败 | 原错误或终止流 | 同左，记录唯一实际派发 |

显式组有至少一个已授权且目录有效的成员才出现在模型列表中。瞬时满载不改变列表。对于有权访问的已配置组，即使所有成员暂时缺失，调用返回 503。未知组按旧规则处理，只有显式组的入口返回 404。

## 5. 联邦边界和兼容性

**导入资格与导出授权分离。** 按候选来源构建导出表，不能仅根据公开模型名或 URL 决定。现有 `share_models`、`share_providers`、`deployment_providers`、`fixed_route_provider` 继续对原本可共享的本地候选生效。旧的普通 Provider 即使指向另一台 RestAI 也保持既有语义。

新建的含 peer 或发现来源的组默认不导出，连 `share_models = "all"` 或命中其中一个成员的 `share_providers` 也不能把该组分享出去。显式把这样的组加入共享列表应报错。需要共享本地子集时，另建纯本地组并授权。导出目录和推理必须使用同一份候选白名单。直连与反向都禁止联邦导入模型二次导出。

| 兼容面 | 必须保持的行为 |
|---|---|
| 原有配置文件 | 无新字段时沿用原严格解析和默认值。未知字段继续报错。不新增远程探测、重试或授权 |
| Provider 简写 | `simple.*` ID、嵌套模型名、Key 覆盖、原有计量名和共享映射不变 |
| 显式部署 | 旧 ID、quota、限流状态、路由绑定和插件契约不变。新 ID 表示独立部署，共用供应商额度时显式共享 quota |
| 联邦 | URL 与反向配置互斥，双密钥分离，Access/Portal 服务身份、目录前缀和隧道白名单不变 |
| 协议 | 保留原生直连无状态 Responses 的显式路径及限制。反向支持目录、Chat JSON/SSE 和[单独授权的固定模型 Responses WebSocket](../README.zh-CN.md#codex-通过反向隧道使用-responses-websocket)。WS 不参加混合组调度 |
| Portal | 保留 Portal 管理的入口、模型、凭据和价格归属。禁止本地新增部署覆盖 Portal 管理的路由 |
| 热重载 | 先完整准备并校验，再一次发布。失败不替换旧代。来源、凭据、证书、过滤或传输变化后不沿用旧授权快照 |

普通业务 API 可以多跳。后续为显式标记的 RestAI 对端增加节点路径与跳数预算，发现重复节点或超限时返回 508。外部客户端传入的路径不能充当可信身份。没有参与该约定的旧网关无法保证端到端防环，原静态配置仍需避免循环。此功能不放宽联邦单跳规则。

## 6. 落地顺序

1. **建立兼容基线（已实现）。** 保留旧文件归一化结果、部署 ID、列表、选路、导出范围和错误码。提取来源表及统一的候选解析结果。
2. **打通显式组（已实现）。** 编译引用式部署，拆分 Federation 的导入准备和导出授权。先准备来源，再编译组和入口，最后按准许的本地候选生成导出表。反向流在显式组准入时预留。
3. **支持业务 API 的目录发现。** 加入显式发现、允许范围、私有目录及按来源的刷新指标。优先复用联邦快照管理，不为每个模型轮询。
4. **扩展协议与策略。** 双端协商能力，旧端缺少声明时只启用旧能力。新增隧道操作需版本化，逐项验证计量和资源归属。再分别评估分层调度、跨节点反馈及多跳防环。多中心会话归属另行设计。

### 实现位置

| 位置 | 职责 |
|---|---|
| [配置展开](../src/gateway_runtime/src/config/simplified.rs)、[导入规则](../src/gateway_runtime/src/config/federation.rs) | 将普通引用展开成静态部署，复用原有 URL 模板和按模型换钥规则。peer 引用与运行时目录共用原始 ID 过滤和别名生成规则 |
| [CLI 加载](../src/core/src/runtime/reload.rs)、[Registry](../src/gateway_runtime/src/extensions/plugin.rs)、[Embed 控制](../src/gateway_runtime/src/integrations/control.rs) | 配置与导入可见性一起校验和发布。旧 Rust 结构体保持不变 |
| [路由校验](../src/gateway_runtime/src/governance/routing/config.rs)、[调度](../src/gateway_runtime/src/governance/routing/execution.rs) | 限制含 peer 组的入口和策略，按已获授权且可用的成员计算权重，在准入时复核容量。每组最多 64 个候选，部署和编译路由总数不设固定上限 |
| [请求引擎](../src/gateway_runtime/src/gateway/engine/mod.rs)、[模型列表](../src/gateway_runtime/src/gateway/engine/catalog.rs) | 复用候选的计量身份和目录快照。保留原有单一别名的错误码。显式组按部署准入，选中后使用该部署的凭据 |
| [联邦](../src/gateway_runtime/src/gateway/engine/federation.rs)、[隧道](../src/gateway_runtime/src/gateway/engine/federation_tunnel.rs) | 按配置代准备来源，分开构建导出授权，按请求读取目录。流许可在同一中心进程内共享 |

### 验收与回滚

可从项目根目录运行以下命令。联邦和 Embed 集成测试会在本机回环地址监听临时端口。

```sh
cargo test --locked -p restai --test federation
cargo test --locked -p restai-embed --features protocols,javascript --test providers_models
cargo test --locked -p restai-gateway-runtime --features protocols,javascript --lib -- config::simplified peer_groups_rank
```

[混合组集成测试](../src/core/tests/federation/provider_groups.rs)覆盖直连与反向节点、受限 Key、私有别名、导出隔离和旧配置升级回滚。上线验收还应按实际环境检查以下场景。

- 跑现有 [Provider 简写测试](../src/gateway_runtime/src/config/simplified_tests.rs)、[联邦集成测试](../src/core/tests/federation.rs)、[Embed 模型测试](../src/embed/tests/providers_models.rs) 和路由、绑定、计费测试。对同一旧配置比较新旧程序的目录、请求实际目标、授权和计量记录。
- 三节点实测旧的普通级联、普通网关接反向联邦、双向共享和仅导入配置。断言业务 API 仍可级联，联邦调用方不能借由组名取到导入模型。
- 按第 2 节做直连与反向两组等价测试。占满流时验证未发送的请求切换，发出后断线验证云端请求数为零。并测撤权、过期、重连、仅控制通道在线、取消 SSE、流许可归还和并发重载。
- 用受限 Key 验证只允许某个成员时不会访问其他来源，列表不泄露私有别名。验证共享全部模型也不能导出混合组。检查每次实际派发只绑定一套本地计量身份。
- 先以独立新模型名试运行，对比选中来源、未准入原因、目录年龄、隧道空闲流、实际派发数和结算记录。回滚时恢复原配置并重载，确认旧别名正常后再降级二进制。旧二进制不会识别新字段。

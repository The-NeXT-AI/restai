# 模型路由、可观测性与统一计量

实现日期：2026-10-17。CLI 与 embed 共用唯一 `PreparedGateway`；默认配置保留旧的固定上游路径。本文是已实现契约，不把未交付的分布式账务、完整 Responses/多模态转换或 OTLP 网络客户端算作本次成果。

## 1. 性能与扩展边界

- 路由、URL、鉴权头、模型字面量、指标句柄、授权/价格身份全部在 prepare 编译；请求不查远程配置、Redis、数据库。
- 内置策略是具体枚举；原生自定义策略每次逻辑请求至多调用一次，不进入 SSE token 循环。
- 预热后的候选选择、共享供应商准入、借用计量证明、融合 model/stream/usage 改写、观测/有界队列入队有零分配回归。**不代表整个 HTTP/TLS/JS 请求零分配**。
- SSE 中没有新增逐 token 共享额度扣减、导出网络 IO、文件 IO、全局锁或逐 token 时钟读取。字节计数是请求局部整数；首次有效内容时间只记录一次。
- 新功能可选；观测默认关闭，usage 分析另行启用。不能宣称解析原始 usage、密码学 trace ID、跨协议转换没有 CPU 成本。
- 1,024 个入口路径、4,096 个 deployment/共享 quota、65,536 个模型规则；每规则至多 64 个候选，编译出的 path/deployment 执行计划至多 4,096 个。保留 debt 的状态 ID 总数最多 4,096，不通过删除再添加 ID 赠送新 burst。
- 指标只使用配置路径、deployment/quota ID、固定状态类别和结果；不把请求 ID、Key、用户输入、任意 metadata 当成时序标签。

## 2. 模型路由

常用的多 Provider / 多模型配置优先使用 `[[providers]]` + `routes.models` 简写，并通过 `GET /v1/models` 发现已配置模型，见 [Provider / 模型配置](providers-models.md)。以下是保留兼容的高级配置，适用于主备、加权、共享配额和独立计价身份。

完整离线示例：`src/core/examples/gateway.toml`。

```toml
[[routing.deployments]]
id = "provider-a"
protocol = "openai"
url = "https://provider.example/v1/chat/completions"
model = "actual-model"
metering_model = "provider-a/actual-model"
api_key_env = "PROVIDER_A_KEY"
weight = 2
max_inflight = 128
failure_threshold = 3
cooldown_ms = 1000
rate = { requests = 600, period_ms = 60000, burst_extra = 20 }
tokens = { tokens_per_minute = 1000000, max_input_tokens = 32768, max_output_tokens = 8192 }

[[routing.models]]
path = "/v1/chat/completions"
model = "public-alias"
deployments = ["provider-a"]
strategy = "weighted"
```

`Route` 的现有 Rust 字段不变，仍需提供合法的基础上游配置；增加模型路由的入口只接受显式注册的模型，未知模型 404，不偷偷落到基础上游。没有模型规则的入口行为保持不变。

支持 `weighted`、按 weight 归一化的 `least_inflight`、按列表主备的 `priority`。同一组可以跨协议/供应商，先运行请求 hook，再按其最终客户端模型选路。实际出站模型及 `metering_model` 在 dispatch 前再次授权。没有权限的候选先过滤，不会占用其上游 rate/并发额度。

自定义协议通过自己的 `decode_request[_async]` 得到 canonical 请求；选路与出站编码复用同次解码，不假设私有 envelope 顶层含 model，不重复调用 JS/异步协议解码。

### 供应商账户共享配额

```toml
[[routing.quotas]]
id = "provider-account"
max_inflight = 256
rate = { requests = 1000, period_ms = 1000, burst_extra = 32 }
tokens_per_minute = 1000000
# 在多个 deployment 中设置 quota = "provider-account"。
```

共享根可以跨模型、deployment、worker 和 reload 约束并发/RPM/TPM；deployment 自己的限额仍同时成立。候选因本地并发/RPM/TPM 或共享 TPM 被拒绝时，不消耗共享账户 RPM；共享 RPM 在候选检查全部通过后才提交，避免 fallback 重复扣减。已选定候选之后发生的授权/编码/传输失败仍按尝试计入 RPM，不通过并发回拨 GCRA 赠送额度。共享根启用 TPM 时，每个引用它的 deployment 都必须提供经过验证的输入/输出上界。节点 token 窗口仍为固定 60 秒，不宣称供应商精确 rolling TPM。没有跨进程/跨机器协调。

### 熔断与 fallback

- 传输/流错误、5xx 增加失败计数；普通客户端 4xx 不熔断。429 直接进入冷却，支持 Retry-After 秒数与 HTTP-date，外部延迟最多采用一小时。
- 冷却后只允许一个业务请求作为半开探测。探测取消、失败不会留下永久占用；成功恢复 closed。
- 熔断、容量、rate、token 预留失败可以在**发送前**选择其他可用候选。整个扫描有上限，不排无界队列。
- **不重放已 dispatch 的推理请求。** 首次遇到真实上游错误仍返回错误，后续请求选择备用。尚未向客户端输出不等于供应商未执行/未计费；本次不提供冒充 exactly-once 的自动重试。
- 并发许可与响应 body 所有权绑定，跨线程 Drop、取消、慢消费者、旧 SSE/reload 都不会复制名额。这里限制逻辑请求生命周期，不是连接池物理 socket 数。

### 扩展选择器

实现 `routing::DeploymentSelector` 并通过 `Registry::register_selector(Arc::new(...))` 注册。配置 `strategy` 引用该名称；保留名称不能覆盖。选择器读取有界候选的 ID/weight/inflight 并给出起点；引擎仍执行授权、容量和配额检查及有界 fallback。原生扩展必须可信、非阻塞；不是进程级安全沙箱。

## 3. 价格与 token 统一

三种身份分别处理：

1. 客户端别名用于选路与客户端语义。
2. `model` 或 Gemini URL 模型是实际发送模型，用于请求证明。
3. `metering_model`（可选）是授权、token 上界、价目表的稳定身份。不同供应商部署同名模型时，用不同身份，不会混用价格。未设置时沿用实际模型。

`ProtocolAdapter::metering_capabilities`、`inspect_metered_request`、`observe_usage`、可信 stream decoder 是扩展契约。内置的零分配证明在 kernel，原生服务端不再维护另一份字段白名单。自定义 Rust adapter 必须显式声明能力并实现证明/最终 usage；未声明的 Rust/JS adapter 不能进入严格计量路径。普通 billing hook 仍不能改变可信扣款。

当前严格路径覆盖 OpenAI/Anthropic/Gemini 的有输出上限、单候选文本与客户端函数工具定义/调用/结果；拒绝图像、音频、provider tools、未知非 token 收费能力。它不执行工具，不把工具事件数当作 token。

Gemini 规范化输入包含 `promptTokenCount + toolUsePromptTokenCount`，输出包含 `candidatesTokenCount + thoughtsTokenCount`；存在 total 时验证一致性，采用 checked arithmetic。缓存输入仍是输入子集，不重复计费。客户端规范化 usage 与可信账务使用同一计算。官方字段语义核对来源：Google GenerateContent API 的 UsageMetadata，2026-10-17；`https://ai.google.dev/api/generate-content`。运营方仍必须验证模型上下界、输出 cap 对推理 token 的约束、货币和价格，示例价格不是实时供应商报价。

### 独立租户 TPM

不启用 accounting 时可使用：

```toml
[[access.token_models]]
model = "provider-a/actual-model"
max_input_tokens = 32768
max_output_tokens = 8192
```

租户设置 `tokens_per_minute`，允许模型需都有对应上界。付费租户可复用 `accounting.models` 的上界；同名 quota/paid 配置不能矛盾。tenant、deployment、共享供应商 quota 的 token 预留同时成立。

输入按可信模型上界、输出按请求 cap 预留；最终可信用量归还差额。它可能保守拒绝短请求，不用 bytes/4 估算冒充资金安全证明。发送前失败全额归还；已发送且取消/缺最终 usage 不退款到新窗口，不把部分 output=0 当最终免费。

严格 OpenAI SSE 在出站时自动强制 include_usage，不要求客户端手工设置。model/stream/usage 原始改写使用一个 Bytes 切片链；跨协议直接在 canonical 编码前设置，不额外整包反序列化。计量激活（BYOK/付费/TPM）时下游默认透出 usage：同协议不再因客户端未设置 include_usage 走解析/编码路径剥除，上游 usage 帧随原始字节透传；跨协议转换在客户端编码时默认附带 usage（仅 OpenAI 客户端协议受该开关影响，Anthropic/Gemini 原生始终上报）。

本机 escrow/journal 的原有资金守恒、未知资金隔离与恢复契约不变；未知用量仍需对账，不自动假定为零。

## 4. 可观测性

```toml
[observability]
enabled = true
trace_context = true
usage = false
metrics_path = "/metrics"
metrics_key_env = "RESTAI_METRICS_KEY"
report_file = "reports.jsonl"
report_capacity = 4096
report_flush_interval_ms = 20
readiness_requires_deployments = false
```

- CLI `/healthz` 是存活；`/readyz` 检查账务可用性。默认不因一个上游不可用摘掉整个实例；可显式要求所有模型组有可探测候选。容量短时满不改变 readiness。
- CLI metrics 只接受 GET 和独立 scrape Bearer 密钥，拒绝复用客户端凭据引用或旧网关密钥值，不在未配置时暴露端点。embed 只提供 `GatewayControl::metrics/ready/deployment_status`，HTTP 挂载与认证由宿主负责。
- 请求指标包括早期 401/403/404/405/429、完成/失败/取消、延迟直方图、阶段时间、字节、可信 token/unknown；还有部署/共享 quota、缓冲/执行/读体、账务及导出器状态。
- 请求报告包含客户端/出站/计价模型、可信 tenant/key ID、deployment、网关 ID、供应商 request ID、W3C trace/parent/span、开始时间和各阶段耗时；不包含 prompt、工具参数、API Key 或任意 metadata。
- 只接受合法 version-00 traceparent；生成新 span，保留父 trace/采样标志，不传播任意 baggage。报告是主机 exporter 的 span 数据，不自带 OTLP HTTP/gRPC 客户端。
- 首字节不是首 token；`first_content_micros` 只在已有协议解码能判断有效文本/工具内容时提供。原始字节透传不为了伪造 TTFT 全面解析语义。不默认逐 token 取时钟或宣称精确 TPOT。
- `Observer::reports_enabled()` 显式启用报告，`on_report` 必须非阻塞。推荐用 `telemetry::ReportQueue`，在宿主独立任务中批量发送给 OTLP/日志/分析后端；溢出计数而不反压网络 worker。
- 可选 JSONL exporter 在单独线程序列化/写文件，active/queued/writing 总量有界；状态可从 metrics 与 SDK status 查询。正常停机最多额外等待 100ms（SDK 还受剩余 grace 限制）；磁盘异常、队列满或强退可以丢观测，**不是资金 journal 或审计 durable ACK**。
- 报告文件禁止与资金 journal 同路径/规范化别名或 Unix inode；文件与目录必须可信。Unix 新文件 0600，不修复既有文件权限。CLI 相对路径以配置文件目录为基准，embed 必须绝对路径；不支持在线换 report sink/容量，需新实例。跨进程文件写入、轮转、压缩由外部日志设施处理。

### 可选 usage 分析不破坏透传

`usage=true` 与 paid/TPM 严格计量不同。原始 SSE 的厂商扩展、无效 usage 或 analytics framing 错误不会使原字节转发失败；这些只产生未知/分析错误。转换 JSON 优先复用已有解码；大包仍进入有界 CPU offload。严格计量则必须拒绝不可信上界和违反 usage 契约的数据。

## 5. Reload 和兼容

路由、别名、候选、凭据与策略快照可重载，失败保留旧代。新增 deployment/共享 quota 在准备阶段仅以弱引用缓存，全部 worker 或 embed generation 准备成功后才显式提交；失败/放弃候选的新增状态可被回收，不会把未发布策略变成必须重启的约束。已发布的状态仍强保留债务，删除后重新添加也不会重置 RPM/TPM/熔断。已开始请求保持自己的快照及许可。已有 deployment 的 rate/token 或 quota 绑定、共享 quota 根策略、租户/价目表上界变化需要新实例，防止清零债务。不要以新 ID 假装同一个外部账户具有新额度。

`Route` 字段未增加。`Config/GatewayConfig/AccessConfig` 增加了字段；既有协议/路由 TOML 保持兼容，但非 loopback 且未配置认证的独立监听器现在必须显式选择 `allow_unauthenticated = true`（仅限可信代理认证边界），否则校验/启动/重载拒绝。该 listener-only 字段默认 false，不加入 embed 的 `GatewayConfig`。Rust 直接构造完整 struct 的调用方需要添加 `allow_unauthenticated: false`、`token_models: Vec::new()` 等默认字段，或使用 `..Default::default()`（适用类型）。`Observer`、`ProtocolAdapter` 新方法都有默认实现，旧实现不用增加方法。

本次没有加入跨节点额度/资金中心、完整 Responses/多模态转换、分布式恰好一次执行或自动财务裁决。不得把本机功能直接宣传成这些保证。

## 6. 验证入口

```sh
cargo fmt --all -- --check
cargo clippy --offline --locked --workspace --all-features --all-targets -- -D warnings
cargo test --offline --locked --workspace --all-features --all-targets -- --test-threads=1
cargo build --offline --locked --bins --examples
python3 scripts/gateway_features_smoke.py
python3 scripts/check_shared_boundaries.py
```

完整性能数据、独立 before/after 源码与二进制哈希、方法与限制见 [性能验收](gateway-v2-performance.md)。功能 CI 不用不稳定的墙钟阈值替代零分配/容量守恒断言。

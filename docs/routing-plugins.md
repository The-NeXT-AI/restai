# RestAI 调度插件设计

[返回总体方案](routing-scheduler.md) · 2026-12-16 · 接口版本 1

**插件决定哪些请求走哪些部署、先后顺序及允许的回退范围。网关逐项校验并执行。** 普通路由无需加载插件。第 1 节演示兼容接口，第 2 节起使用分层调度插件。

## 在同一条本地推理路由上组合插件

`restai.tiered_v1` 支持 `model = "*"`，精确匹配优先。省略部署的 `model` 会转发请求模型。`PolicyScope.model` 是配置选择器，`PlanInput.model`、软亲和和观察事件使用本次实际请求的模型。候选可使用不同推理协议，插件看到的是经过授权的候选及其上游协议。计量身份必须一致。

执行顺序为请求过滤、流量决策、部署准入、协议转换、`HttpPolicy::prepare_deployment`、`on_upstream_request`、实际发送和响应过滤。宿主可在 `prepare_deployment` 使用选中部署的 ID 与 URL 准备鉴权。默认调用原有的 `prepare_inference`。URL 可含敏感查询参数，不应写入日志。发送前的 `upstream_deployment` 报告实际部署 ID，宿主无需从鉴权头反推选中项。

切换额度域会重用已编码的正文和 HTTP 策略的改写结果。仅当整个组可以安全重放这些内容时，宿主才可让 `allow_deployment_replay` 返回 `true`。每个目标仍使用其配置的静态密钥。临时签名、限定目标的授权头或一次性票据应保留默认值。分层策略仍不适用于联邦转发、内置工具循环、请求字段规则、独立资源操作及 WebSocket 会话。

### 嵌入式宿主的请求生命周期

从 v0.4.0 起，Rust 的 `Filter::needs_upstream_json` 可选择启用 `on_upstream_request` 或其异步版本。JavaScript 的 `hooks.on_upstream_request(body, state, ctx)` 与同一模块的入口和响应钩子共享本次请求的状态。它看到供应商编码及 HTTP 准备后的 JSON，无法读取传输凭据。改变模型、流模式或受保护的输出上限会导致拒绝。允许收紧 `max_tool_calls`。每一轮内置 MCP 推理都检查该轮的 JSON，重试则复用已经检查的字节。对正文签名的宿主应保证签名之后的检查只读。WebSocket、独立资源和联邦传输不属于此钩子的覆盖范围。

兼容旧式独立出站脚本时，设置 `filter = true` 和 `upstream_only = true`。仅执行出站钩子，缺少此导出时改用 `on_request`。宿主自行编码的独立 JSON 请求可调用 `Registry::prepare_upstream_json`，每次调用创建独立的过滤器实例。

宿主可在经过认证的 HTTP 推理请求扩展中插入 `routing::CredentialOrder { deployments, rotate }`，只在无绑定的 `priority` 组内收窄候选并调整先后。空集、重复或越界 ID 都会被拒绝。设为 `rotate: true` 表示宿主明确允许在收到 401、403、429 或 5xx 后向同一端点的下一个静态密钥重放。请求有副作用时不要开启。不得与独立重试预算、动态签名、BYOK 或计费票据组合使用。受信任的 HTTP 策略也必须显式同意重放。网络传输异常不会触发引擎的自动密钥轮换。

`Observer::for_request` 可从请求扩展中选取与本次请求关联的观察器，响应流结束前始终保留。实现 `traffic_enabled` 和非阻塞的 `on_traffic` 可接收分层决策、尝试结束和请求结束事件。此观察器与脚本隔离，独立于流量策略的 `observe` 能力。最终报告通过 `reports_enabled` 与 `on_report` 获取。

## 1. 当前就能运行的 Rust 灰度插件

[可运行的集成测试](../src/embed/tests/routing_plugin.rs) 在两个本地 mock 之间分流。宿主通过 `Registry::register_strategy` 注册工厂，构建时传入 `EmbeddedGateway::builder(config).registry(registry)`。策略按下面的现有配置生效，两个部署和入口的完整定义见测试。

```toml
[[routing.policies]]
name = "rollout"
selector = "canary"
options = { every = 4 }

[[routing.models]]
path = "/v1/chat/completions"
model = "chat"
deployments = ["stable", "canary"]
strategy = "rollout"
```

```sh
cargo test --locked --offline -p restai-embed --features protocol-openai --test routing_plugin
```

在单实例顺序测试里，前 8 个请求中第 4、8 个优先使用 canary，可在准入失败时回到 stable。其他请求只返回 stable，避免常规流量因主池繁忙进入灰度。第 9 个请求前把 `every` 热重载为 0，第 9–12 个请求都走 stable。随后 stable 返回 429 并触发熔断，下一请求按当前实现返回 503，未切入已关闭的 canary。该示例按组内序号抽样，重载会重建组，不能保证多 worker 下同一用户稳定命中。

| 已有扩展点 | 当前能力和边界 |
|---|---|
| [DeploymentSelector](../src/gateway_runtime/src/governance/routing/selector.rs) | 接收全组信息，返回起点，随后环扫。只作旧接口兼容，不适合限制候选或处理权限敏感数据 |
| [RoutingStrategyFactory / RoutingStrategy](../src/gateway_runtime/src/governance/routing/policy.rs) | `prepare(options)` 构造策略，`rank` 对通过 eligible 的候选输出有序子集。索引是过滤后数组中的位置。手动渠道、强绑定命中不调用 rank。原接口没有显式拒绝语义或结果回调 |
| [Registry](../src/gateway_runtime/src/extensions/plugin.rs) 与 [QuickJS](../src/gateway_runtime/src/extensions/javascript/mod.rs) | Rust 策略需要宿主编译注册。使用 `javascript.routing` 注册独立流量脚本，再在分层策略中声明可用能力 |

[LiteLLM 的自定义路由](https://docs.litellm.ai/docs/routing)提供了让应用选择部署的参考。RestAI 还需要保留发送前准入回退，适合让插件一次交出完整计划。直接改写请求的 `model` 无法表达禁用候选、回退边界和拒绝原因。

## 2. 流量管理权限

在每个公开模型的分层策略上可选挂一个决策插件，整组只调用一次。一个请求只能有一个最终决策者，避免多个插件反复覆盖。内置算法先产生默认顺序，插件可直接采用或按授权修改。常规请求过滤器没有调度权限。

| 能力 | 插件可以做什么 | 宿主的限制 |
|---|---|---|
| `order` | 调整同层优先顺序，如低延迟优先，按租户分流 | 默认必须返回各层全部可见候选，每个恰好一次。不得升降层 |
| `subset` | 排除灰度版本、摘除慢节点、只允许指定供应商、关闭备池 | 只能缩小集合。禁止把原本有合格目标的高层整层删掉后直接导入低层。想强制切主备由宿主更新策略。任意分流的可互换部署应放在同层 |
| `reject` | 对匹配流量主动停流或限流 | 仅允许枚举 `maintenance` → 503、`throttled` → 429。短期等待提示由宿主限定，不能返回任意响应体 |
| `retry_limit` | 缩小本次允许的尝试次数，设置为 1 可禁止重发 | 有效次数为策略上限和插件上限的较小值。不能开启关闭的重试、改变可重试错误或延长截止时间 |
| `observe` | 根据实际命中、拒绝和完成统计调整后续分流 | 仅提供本策略的脱敏反馈，不能修改已执行的请求或直接开关全局熔断器 |

权限由节点本地注册白名单与具体策略授权取交集。配置申请超出白名单直接拒绝发布。Portal 目录只能指定内置的分层算法，不能上传代码、选择调度插件或扩大能力。Rust 原生代码属于可信宿主，接口约束不等于进程隔离。

### 目标配置

以下片段替换总体方案示例的 `routing.policies` 块，继续引用 `chat-ha`。A、B 为稳定版本，C 为灰度版本，D 为备池。这里按会话或请求分桶，命中后由插件明确排序，稳定版本间沿用默认加权顺序。

```toml
[[routing.policies]]
name = "chat-ha"
selector = "restai.tiered_v1"

[routing.policies.options]
tiers = [
  { members = ["a", "b", "c"], balance = "weighted" },
  { members = ["d"], balance = "weighted" },
]

[routing.policies.options.plugin]
name = "rollout-v1"
api_version = 1
capabilities = ["order", "subset", "observe", "retry_limit"]
on_error = "reject"
options = { canary = "c", basis_points = 500 }
```

`basis_points = 500` 表示选中约 5% 的分桶，**不保证实际发送占比为 5%**。主池中 C 不可见或准入失败时，选中的流量仍可能由稳定版本接收。5% 是发布范围，不能拿它作为计费或硬限额。

## 3. 执行契约与数据边界

保持现有两个 Rust trait。请参阅 [Rust 公共接口](../src/gateway_runtime/src/governance/routing/traffic.rs) 和 [Native / JS 集成用例](../src/embed/tests/tiered.rs)。新策略使用独立的 `Registry::register_traffic_policy`、`TrafficPolicyFactory::prepare` 和下列接口。注册、预编译、校验均在配置发布前完成。每个模型组、每个 worker 的准备过程可能重复执行，工厂不能依靠全进程只执行一次。

```rust
// 主要接口节选
trait TrafficPolicy: Send + Sync {
    fn plan(&self, input: &PlanInput<'_>, out: &mut PlanBuilder) -> Result<Decision>;
    fn observe(&self, _event: &TrafficEvent) {} // 在有界后台消费者中执行
}

enum Decision {
    UseDefault,
    Apply,
    Reject(RejectKind),
}
```

- **输入**包括公开模型、入口标识、是否流式、剩余时间、最大尝试数、稳定分桶，以及通过硬过滤的候选。每个候选携带本次局部索引、部署 ID、层号、协议、默认顺位、权重、并发占用及上限、熔断快照。当前不含预测成本和首 token 延时。输入快照不能当作已获得名额。
- **分桶**由网关按实例随机种子对策略、入口、公开模型、身份和宿主提供的可信会话标识做散列，映射到 0–9999。无会话时对请求序号做随机化散列，标记为请求级。不要用客户端自填的租户标签。可信会话在同实例普通 reload 时保持分桶，不保证跨节点或重启后一致。不把密钥、原始身份、提示词、任意头、供应商 URL 或账本交给插件。
- **输出**由 `PlanBuilder` 接收局部索引顺序与可选的 `max_attempts`。校验非空、长度不超过 64、无重复、不越界、层号单调、权限匹配且次数至少为 1。插件不能自行构造 URL、凭据、上游模型、计费身份、跨组请求或并行请求。旧 API 的空序列不能隐式解释为新 API 的拒绝。
- **结果**为 `UseDefault` 时使用引擎生成的完整顺序，`Apply` 时严格执行插件子集，未返回的目标不得自动补回。两种模式都只能访问本请求已授权集合。`Reject` 不得附加候选，终止时零发送。插件显式拒绝、有效计划耗尽、插件异常三者分开统计。

### 灰度策略的决策示例

以下是 Rust 和 JS 共用语义的伪代码，`defaults` 已按层和权重排好，`canary` 必须在第 0 层。注册时校验灰度比例在 0–10000 内，并要求至少有一个稳定成员。

```text
stable = defaults 去掉 canary，保留原顺序
若 bucket < basis_points 且 canary 在可见集合中
    返回 Apply([canary] + stable, max_attempts = 1)
若 stable 中存在第 0 层成员，或可见集合本来就没有第 0 层成员
    返回 Apply(stable, max_attempts = 1)
否则
    返回策略错误，按 on_error = reject 结束
```

引擎在可见集合为空时直接返回既有权限或参数错误，不调用插件。若默认顺序为 B、A、C、D，灰度请求计划为 C、B、A、D，普通请求计划为 B、A、D。普通请求遇到 B 和 A 满载时可以去 D，绝不回到 C。这里的主池可用性以插件批准的集合为准。灰度候选的排除属于流量规则，合规硬约束必须先由宿主执行。

## 4. 请求生命周期和故障处理

1. **准备**。将各层编译为成员掩码。插件校验版本、候选全集、权限、参数和资源预算。旧策略保留原入口，不能把旧 selector 直接提升为新接口。未启用插件时不创建插件任务或 JS VM。
2. **决策**。在 `PreparedRouting::resolve_request` 已解析模型、校验身份并过滤候选后，进入新分层分支。先构造默认顺序，再执行一次 plan。校验通过才进入 `admit`。插件不占用部署、origin、半开探针和 token 预约。原生按固定容量缓冲操作，JS 用单独的异步分支，等待算入请求预算。
3. **执行**。每次准入重新校验授权和可用性。发送前只沿计划前进。开启原部署重试时只重入原目标，后续跨部署模式只能使用计划剩余部分。失败、SSE 事件、重试、配置重载均不得触发本请求重新规划。强绑定、手动目标、状态资源保持总体方案的互斥规则。
4. **反馈**。对获准使用 `observe` 的插件，以有界非阻塞队列发布 `decision`、每次真实发出的 `attempt_end` 和一次逻辑 `request_end`。事件携带代际、策略、候选 ID、阶段、结果分类、跳过次数和耗时。只在上游完成、失败或取消时结束该次尝试。区分下游取消和上游故障。队列满时丢弃并计数，允许乱序与丢失，不能用于精确限流或结算。
5. **更新**。原生插件的消费者可为同代实例发布只读统计快照，后续 plan 读快照降权、暂时排除或逐步恢复。按部署版本隔离样本，限制条目数和 TTL。旧代请求反馈只投向旧实例。热重载失败保留原策略，回滚不重置额度或熔断债务。

| 故障 | 处理 |
|---|---|
| 未注册、版本不匹配、非法配置、缺少执行能力 | `--check`、启动或 reload 拒绝该快照 |
| 越权、跨层、索引重复、空计划或非法输出 | 丢弃整份计划，503，零发送。禁止截断后继续 |
| 插件返回错误、panic、超时或执行池满 | 默认 503。只有纯排序插件可显式选择 `on_error = "builtin"`，退回本次原有默认顺序。带过滤、拒绝、压缩重试权限时禁止自动回退 |
| 有效计划被准入全部拒绝 | 只在计划内按总体方案归并 429 或 503，禁止重新规划扩大候选 |
| 反馈处理失败或队列满 | 记录丢弃和错误，不阻塞响应或影响计费 |

`catch_unwind` 只能处理可展开的 Rust panic。原生同步代码无法靠 Tokio 超时强行抢占，必须可信且非阻塞。插件块 `timeout_ms` 默认 1000，可配置 1–60000。同步代码返回后检查预算并丢弃逾期结果。不得把网络查询、磁盘 I/O 或远程控制面 RPC 放在同步 rank/plan 中。

## 5. QuickJS、发布与验收

### QuickJS 配置与返回值

[本地配置](../src/core/examples/tiered-routing.toml) 与[示例脚本](../src/core/examples/traffic-canary.js) 可以直接用于 CLI 和启用 `javascript` 的 embed。脚本通过 `[[javascript]]` 声明 `name`、`path` 和 `routing = ["order", "subset", "retry_limit"]`，分层策略中的 plugin.name 指向它。脚本路径相对配置目录，embed 通过 `.base_dir(...)` 指定。角色独占，无 fetch、文件、环境变量或普通过滤器上下文。脚本声明与插件块各自的超时同时生效。

```js
export const routing = {
  plan(input, options) {
    // 输入已按默认优先级排序，保留默认顺序并禁止额外发送。
    return { decision: "use_default", max_attempts: 1 };
  }
};
```

| 返回值 | 要求 |
|---|---|
| `{ decision: "use_default" }` | 使用完整默认顺序 |
| `{ decision: "apply", order: [1, 0, 2] }` | 数组元素为本次 candidates 的局部索引，示例假定 0 和 1 同层，2 为备池 |
| `{ decision: "reject", reason: "throttled" }` | 需要 reject 权限，也可以使用 maintenance |

前两种结果可附加 `max_attempts`，需要 retry_limit 权限。必须返回同步对象。每次请求在独立 VM 中执行，不能依赖模块全局变量跨请求保留。安装时检查导出和资源授权，实际调用时检查结果。队列和实例有界，取消或超时后不接纳迟到结果。

JS 不接受 observe 权限。原生插件的反馈队列按网关实例共享，容量 1024。接收方必须及时处理事件，否则同实例的其他订阅者也可能丢失反馈。监控 `restai_routing_feedback_dropped_total`、`restai_routing_plugin_errors_total` 和 `restai_routing_plugin_fallbacks_total`。

### 灰度与回滚

建议先用离线流量验证插件分流，随后小范围发布。若需撤销灰度，先将比例调零并确认新代生效，再解除插件引用并从候选组移除灰度成员。仅解除插件引用会让内置加权重新选中灰度渠道。

### 验证

```sh
cargo run --locked -- --config src/core/examples/tiered-routing.toml --check
cargo test --locked -p restai-embed --features protocol-openai,javascript --test tiered
```

When an embedded host enables `binding.host_managed_identity`, it must supply a trusted
`RoutingIdentity` extension for bound routes even with shared gateway API key authentication.
An authenticated access or portal identity still takes precedence. Missing host identity
fails closed so clients cannot share the binding of the internal gateway token.

## v0.5.0 宿主集成

静态凭据池使用 `CredentialOrder::ranked` 对已授权的候选排序，输入为逻辑部署 ID、优先级、使用率和权重。优先级越小越靠前，同级先按使用率升序、再按权重降序，完全相同时保留输入顺序。只有最高优先级的全部候选都达到宿主指定的阈值，才优先按使用率排序。排序不会跳过部署准入、同端点重放校验和熔断检查。

在每个请求的扩展里传入一份新的 `CredentialAttempts::default().clone()`，保留原句柄，在 `handle` 返回后用 `take()` 取出尝试的部署和 HTTP 状态。没有状态表示传输错误。跳过的部署不产生记录。共享静态密钥可通过 `HttpPolicy::credential_auth_failures` 将 401 和 403 纳入部署原有的失败阈值、冷却和半开探测，默认关闭。用户独立授权、签名或 BYOK 不应启用这一选项。

`RequestReport` 增加可选的 `reasoning_tokens`、`cache_write_5m_tokens`、`cache_write_1h_tokens`。这些细项已包含在对应的总数中。只有 `usage_complete` 为真时才把完整用量用作最终统计。缺失细项保持未知。

嵌入方可以实现 `server_tools::ClientTransport`，把已授权的双向传输交给 `ClientSession::connect`，由 RestAI 管理 JSON-RPC 初始化、分页、工具名称检查和调用。传输方负责进程、网络权限、认证和截止时间。中断时丢弃会话，禁止自动重放工具调用。此接口不会放宽网关内置 HTTP MCP 的显式白名单、只读授权和网络约束。

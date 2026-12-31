# RestAI 路由调度

2026-12-16 · 基于 `e1a51e0` 的调度扩展。旧的模型路由和绑定行为保持不变。

## 使用指南

从 [tiered-routing.toml](../src/core/examples/tiered-routing.toml) 和 [traffic-canary.js](../src/core/examples/traffic-canary.js) 开始。示例在三个回环端口上配置 OpenAI 兼容服务。只有检查配置和集成测试无需自行启动上游。使用纯内置策略时删除 `[[javascript]]` 和 `[routing.policies.options.plugin]` 两段，并从分层成员及模型部署集合同时移除不应接流量的灰度部署。

| 入口 | 运行规则 |
|---|---|
| 本地配置 | 在第 3 节的 options 下指定 1–8 层，每组最多 64 个部署。本地推理支持跨协议、注册的编解码器、请求与响应过滤器、HTTP 策略、静态密钥或宿主动态鉴权。模型可写为 `*`，部署省略 `model` 时沿用请求模型。同组计量身份仍需一致 |
| Rust / QuickJS | 参见[插件契约](routing-plugins.md)。启用插件后仅在插件批准的候选中逐层准入 |
| 软亲和 | 设置 `routing.policies.options.affinity_ttl_secs` 为 1–86400。embed 宿主注入可信 `HostContext.metadata["routing_session"]` 字符串和已认证身份（access 或 `RoutingIdentity`）。成功后在实例共享的 8192 项 LRU 内记录目标，TTL 自上次成功起算。缺失身份、空会话或超过 256 字节时不生效。不读取客户端自报的 HTTP 头 |
| Portal | 目录的 `models[].routing.strategy` 使用 `restai.tiered_v1`，在 `upstreams` 之外增加 `tiers`，成员用目录上游模型 ID。最多 16 个上游，按入口过滤后生成内部部署 ID。限定同协议 OpenAI Chat 或 Anthropic Messages 入口，不允许拼接 sticky、BYOK、远程脚本或跨账户重试。先升级节点再下发 |
| 跨部署重试 | 默认关闭。仅当供应商确认临时 429 未开始生成，并且管理员确认各 quota 属于独立额度域时，才将 `routing.policies.options.on_temporary_429` 设为 `"next_deployment"` 并配置模型 `retry = { enabled = true, max_retries = 1 }`。同账户部署必须共用显式 quota。至少两个域、相同上游协议与真实模型、无 access、Portal 或 BYOK。绑定 HTTP 策略时须显式允许重放。不会凭不同 URL 推断独立性 |
| 指标 | 在原有 metrics 入口查看 `restai_routing_decisions_total`、`restai_routing_skips_total`、`restai_routing_attempts_total`、`restai_routing_duration_micros_total`、`restai_routing_plugin_errors_total`、`restai_routing_plugin_fallbacks_total` 和 `restai_routing_feedback_dropped_total` |

分层策略的实现位于 [tiered.rs](../src/gateway_runtime/src/governance/routing/tiered.rs)。多机一致性、按真实首 token 延迟或预测费用自动排序仍属后续评估项。下文保留调研、算法依据和发布建议，指标以本节实际名称为准。

首版假设是运维已确认池内及池间提供同一模型契约，流量比例按请求数衡量。若某个备用模型的质量、数据区域或计费条款有差异，应使用独立公开模型。自动按提示词选择便宜模型、跨区域容灾均需额外授权和质量评测。

## 1. 公开需求与产品取舍

以下 issue 用来提炼场景，不能据此推断发生频率或判断最新版仍有相同问题。链接均在本次调研中查阅。

| 公开反馈 | RestAI 要保证的行为 | 顺序 |
|---|---|---|
| [New API #6552](https://github.com/QuantumNous/new-api/issues/6552) 用户希望高优先级独占正常流量，低优先级只作备份 | 主池可准入时备池流量为零，能看到每次进入备池的原因 | 首版 |
| [LiteLLM #27823](https://github.com/BerriAI/litellm/issues/27823) 所有部署冷却时，SDK 缺少机器可读的等待提示 | 仅从当前调用方有权使用的候选计算恢复提示，区分限流和故障 | 首版 |
| [LiteLLM #45312](https://github.com/BerriAI/litellm/issues/45312) 一个 BYOK 客户的限流波及其他客户 | 保留现有 BYOK 隔离，区分部署、账户与调用方限流 | 首版回归 |
| [New API #6571](https://github.com/QuantumNous/new-api/issues/6571) 亲和命中低优先级后，重试反复选中同一失败渠道 | 按实际尝试记录排除目标，禁止用重试计数推算层级 | 跨部署重试 |
| [LiteLLM #38078](https://github.com/BerriAI/litellm/issues/38078) 多轮 Agent 分散到不同实例，影响前缀缓存复用 | 同一把 API Key 下可以有多个独立会话，软亲和允许容量不足时换路 | 会话优化 |
| [LiteLLM #21270](https://github.com/BerriAI/litellm/issues/21270) 候选选择的二次复杂度引发性能顾虑 | 编译期建索引，决策只读一次快照，限制候选数并测试最坏路径 | 首版 |

### 成熟网关可以借鉴什么

| 参考 | 已有做法 | 对本项目的启示 |
|---|---|---|
| [Azure API Management](https://learn.microsoft.com/en-us/azure/api-management/backends?tabs=portal) | 优先级组内可以加权，支持熔断、会话关联和 Retry-After。官方说明不同实例的状态不完全同步 | 以数组顺序定义主备。RestAI 额外允许本地容量耗尽触发溢出，明确实例边界 |
| [LiteLLM Router](https://docs.litellm.ai/docs/routing) 和 [执行模型](https://docs.litellm.ai/docs/router/learn/concepts) | 区分模型组、部署顺序、组内策略及跨模型回退 | 复用现有公开模型组。把“选择另一个部署”和“更换模型”拆开授权 |
| [New API 请求策略](https://docs.newapi.pro/zh/docs/guide/feature-guide/system-settings/settings-request-policies) | 可配置重试预算、渠道优先级及绑定后的重新选择 | 只保留一个端到端重试预算。换层不刷新次数，跨部署模式不回到失败渠道 |
| [Cloudflare AI Gateway](https://developers.cloudflare.com/ai-gateway/features/routing/dynamic-routing/json-configuration/) | 支持条件、比例、额度和失败分支 | 首版只允许有序池，便于静态验证无回环。后续按可信租户配置选择策略，禁止客户端自报高权限标签 |
| [OpenRouter](https://openrouter.ai/courses/control-routing/provider-selection) | 支持供应商范围、隐私约束、价格、吞吐和延迟偏好 | 必须满足的约束先过滤，只有剩余候选才能比较性能与成本 |
| [Kubernetes Gateway API Inference Extension](https://gateway-api-inference-extension.sigs.k8s.io/) | 自托管推理可通过端点选择器利用引擎侧状态 | RestAI 主要看 HTTP 部署。自建集群的 GPU 队列和 KV 缓存交给集群调度器，缺少数据时不推算 |

## 2. 原有路由能力与约束

- [配置与校验](../src/gateway_runtime/src/governance/routing/config.rs) 和 [执行层](../src/gateway_runtime/src/governance/routing/execution.rs) 已按入口和模型编译，精确模型优先于 `*`。每组最多 64 个部署，部署总数和展开后的入口与部署组合各有 4096 上限。`weighted`、`least_inflight`、`priority` 可直接用，`fixed` 经命名策略使用。
- [选择器](../src/gateway_runtime/src/governance/routing/selector.rs) 返回起点，[原生策略](../src/gateway_runtime/src/governance/routing/policy.rs) 可返回完整顺序。内置加权用序号对权重总和取模，最少在途按在途数除以权重选首位。两者随后都按数组环扫，无法表达层内重分配与严格备池。
- `PreparedRouting::admit` 已处理半开探测、部署和共享账户并发、origin、RPM、TPM 预约。共享 RPM 最后提交，部署 RPM 在部分检查前已可能消耗。`Lease` 负责归还可逆资源，不能承诺所有失败都有退款。`StateBank` 跨同实例 worker 和热重载保留债务。
- [绑定示例](../src/core/examples/routing-bindings.toml) 支持 API Key 加模型的 SQLite 持久绑定、手动渠道及指定原因迁移。冷路径在最终准入之前写入绑定。容量不足不会自动迁移，直接套用到备池可能把一次溢出永久固定。
- [简写入口](../src/gateway_runtime/src/config/simplified.rs) 生成 `weighted`。仓库默认 [restai.toml](../restai.toml) 两个入口各列出一个模型，未给出多供应商池。[Portal 目录](../src/gateway_runtime/src/config/catalog.rs) 已能下发三种内置策略、每组最多 16 个上游及 sticky，计费锚定公开模型。
- [HTTP 主链路](../src/gateway_runtime/src/gateway/engine/mod.rs) 在选中部署后才改写模型、转码、绑定供应商及计量。[限流重试](../src/gateway_runtime/src/gateway/engine/inference_retry.rs) 默认关闭，开启后只对明确的临时 429 在原部署重新准入，受首次限流后的 8 秒窗口和原响应头截止时间限制。联邦转发已禁用此类重试。

### 为什么需要分层

假设主池 A、B、C 权重分别为 6、3、1，独立备池 D 权重 1。无绑定、请求独立、其他容量充足。下表是按代码和算法推导的长期比例，不是生产压测。

| 场景 | 现有四部署平铺 weighted | 提议的分层加权 |
|---|---|---|
| 全部正常 | A、B、C、D 各占 6/11、3/11、1/11、1/11 | A 60%，B 30%，C 10%，D 0% |
| A 持续熔断 | A 的 6 张票顺延到 B。B 9/11，C、D 各 1/11 | B 75%，C 25%，D 0% |
| A、B、C 共用账户且并发已满 | D 100% | D 100%，记录共享并发不足 |
| 四个部署并发都满 | 503 | 503，无上游发送 |

现有 `priority` 可以让 D 只做备用，但 A 持续可用时 B、C 也没有流量。因此保留旧算法的确定性，另增显式分层策略。

用 Python 3.13 的 `Random(20261216)` 对第 4.1 节的公式做了独立抽样。每轮按 A、B、C 顺序各取一次 `1 - random()`，先统计排序首位，再移除 A 统计剩余首位。100,000 轮里，正常时 A、B、C 分别为 59,917、30,024、10,059 次，移除 A 后 B、C 分别为 74,989、25,011 次。这个实验只验证分配公式，未模拟并发准入和请求时长。

## 3. 首版配置与接入范围

只在显式 `routing.models` 上启用。首版覆盖无状态、同协议的 OpenAI Chat Completions 和 Anthropic Messages 普通 JSON 与 SSE，限静态凭据、固定上游模型、相同计量身份及相同工具与参数契约。允许不同供应商的部署别名，等价性由运维在上线前用契约用例确认。保留现有 access 校验。其他入口继续使用原策略。

按当前默认配置试点时，优先选 `/v1/messages`，它直接对接 Anthropic。拿到第二个等价部署后，将该入口的 `routes.models` 简写替换为显式路由，补齐入口上游协议与地址，保持公开模型名不变。另一个 `/v1/chat/completions` 入口仍需 OpenAI 到 Anthropic 转换，待验证各候选转码、工具调用和用量一致后再启用分层。两条入口若共用账户，应同时改为显式配置并复用同一 quota，后者暂时保留原单部署策略，因为简写生成的部署没有账户 quota。

下面是 **TOML 片段**。假设已有路由和四条 deployment，部署权重沿用上表，A/B/C 的 `quota` 指向主账户，D 指向独立账户。完整示例见 [tiered-routing.toml](../src/core/examples/tiered-routing.toml)。

```toml
[[routing.policies]]
name = "chat-ha"
selector = "restai.tiered_v1"

[routing.policies.options]
tiers = [
  { members = ["a", "b", "c"], balance = "weighted" },
  { members = ["d"], balance = "weighted" },
]

[[routing.models]]
path = "/v1/chat/completions"
model = "chat-default"
deployments = ["a", "b", "c", "d"]
strategy = "chat-ha"
retry = { enabled = false }
```

- 复用 `RoutingPolicyConfig.options`，由强类型结构严格反序列化。只在命名策略内识别新选择器，禁止与宿主同名注册静默冲突。保持现有公开 Rust 结构和插件签名。层级是模型策略属性，同一部署在其他模型下可处于不同层。
- `--check`、启动、embed 构建和热重载执行同一校验。层数建议 1–8，每层非空，全部成员构成模型部署集合的严格分区。未知、重复、遗漏、空层、未知字段、未知算法、未满足协议与计量条件均拒绝整份新快照。权重继续取部署正整数。
- 首版新策略拒绝与通配模型、持久绑定、迁移、BYOK、跨协议、联邦导入导出、Server Tools、请求改写插件及有状态资源组合。手动渠道头在分层路由上拒绝，避免指定备池绕过规则。已有旧策略及其他模型不受影响。
- 同部署重试仍由现有 `inference_retry` 逐字段继承。示例显式关闭，便于确认一次请求至多发出一次。分层本身不会打开重试。全局开启重试时，原部署重新准入可复用 `admit_pinned` 并复查授权，不能重新抽样。

## 4. 请求怎么走

```mermaid
flowchart TD
  A[认证、入口和模型解析] --> B[从当前配置快照取模型组]
  B --> C[按权限和协议过滤]
  C --> D[按层生成默认顺序]
  D --> P{可选插件决策与宿主校验}
  P -->|默认或批准的计划| E{当前候选准入}
  P -->|拒绝或非法计划| R[终止且不发送]
  E -->|本地资源不足或熔断| F{还有候选吗}
  F -->|有，先同层后下一层| E
  F -->|无| G[归并拒绝原因并返回]
  E -->|成功| H[锁定 deployment 和 origin]
  H --> I[转码、计量、租户准入]
  I -->|失败| J[释放资源并结束]
  I -->|成功| K[请求上游]
  K -->|明确临时 429 且开启原有重试| L[预算检查、等待、原部署再准入]
  L -->|成功| K
  L -->|失败| M[返回限流结果]
  K -->|成功或其他结果| N[完成响应、结算、释放与观测]
```

### 4.1 编译和排序

在 [routing](../src/gateway_runtime/src/governance/routing/) 使用私有 `tiered.rs` 和 `Strategy::Tiered`。将成员名一次性解析为组内位置，每层预编译 `u64` 掩码和算法。复用 `CandidateOrder` 的边界及去重，继续由引擎掌控准入。现有插件只拿到过滤后的候选且没有准入失败原因，无法单靠插件完成配置全集验证和错误归并。

1. 先调用现有 `eligible`，按组内位置构造可见掩码。权限、租户、协议和平台限制是硬约束。禁止仅因权限失败而改用配置之外的目标。实际准入时复查动态限制。
2. 层顺序绝对优先。每层用只读快照计算每个候选一次排序键，按键升序输出。容量和熔断由准入做权威判定，排序不占探针、不预扣、不等待。先实现一次生成完整顺序，总复杂度至多 O(n log n)，n ≤ 64。若基准显示备层排序显著消耗，再按需展开。禁止在比较器中反复读取实时原子值。
3. `weighted` 使用加权无放回抽样。对各成员生成独立均匀数 U ∈ (0,1)，排序键为 `-ln(U) / weight`。每次失败移除一个候选，剩余者仍按相对权重竞争。建议从每个 worker 独立随机种子、组序号和成员位置派生随机数，测试注入固定种子。用开区间映射避免 0 和 1，平局按组内位置。比例是长期期望，短窗口不保证精确。
4. 可选 `least_inflight` 对全层按 `(inflight + 1) / weight` 升序，用 u128 交叉乘法，平局按组序号轮换。适合长短流混合，权重代表相对处理能力，硬上限仍用 `max_inflight`。此定义只在新策略内生效。

### 4.2 插件决策、准入和资源所有权

上一步产生默认顺序。启用调度插件时，在首次准入之前生成一次经校验的最终计划，后续只尝试计划内的部署。插件排除的部署不再参与主池可用性判断。插件可以限制额外发送次数，不得改变重试错误分类。执行结果通过有界队列反馈给原策略实例。第 3 节限制的请求改写插件与这里的调度插件是两个独立接口。

复用原有 `admit` 单候选准入循环，分层策略通过 `Blocked` 聚合跳过原因。旧策略沿用原有错误聚合规则。新策略对每个成员最多执行一次准入，沿用已有原子限额竞争次数上限。所有候选共用原始请求、跟踪 ID、快照和全局/路由许可。

| 发生点 | 决策 | 资源语义 |
|---|---|---|
| 全局、入口、租户、认证、下游输入错误 | 立即返回原错误 | 不换池绕过限额 |
| 熔断未到期、半开已有探针、部署或共享并发满、origin 忙 | 尝试下一候选 | 可逆占用必须先释放。仅实际准入可竞争半开探针 |
| 部署或共享 RPM/TPM 用完 | 尝试下一候选 | 共享 RPM 保持最后提交。部署 RPM 按现有 GCRA 语义，缺少回滚能力时记录已消耗次数 |
| 所有授权部署均要求显式输出上限但请求缺失，或上限超出所有授权部署的约束 | 在占用前校验并返回客户端参数错误 | 只看授权集合。部分部署不兼容时只排除它们，不能当成上游限流 |
| 已选定目标后的编码、真实输入 token 校验、账本或租户准入失败 | 结束请求 | 按现有生命周期释放，不重新解析或换供应商 |
| 已发送但超时、连接中断、5xx、错误体不明、SSE 已开始 | 当前请求不换路 | 记录结果，按既有规则影响后续请求，未知用量不按零退还 |

**拒绝归并只用于新策略。** 无模型返回 404，无权访问返回 403，缺少身份保持既有 401。授权且静态兼容的候选全部明确受限流阻挡时返回 429。混合故障、并发满或普通熔断返回 503。已有上游真实响应按当前协议映射保留。不要把“无法选中”一律伪装成网关拥堵。

当前 `gate` 只保存时间与探针状态，不能区分 429 和 5xx。部署状态增加了独立的单调时钟 `limited_until`，只由静态凭据的明确临时限流推进，沿用现有冷却上限和 `fetch_max`。它用于诊断，不授予准入。普通熔断、未知原因或状态竞争不明确时按 503 保守处理。只在所有可选目标均有可信恢复时间时，先按各自的 `State::now()` 换算剩余时长，取每个目标各项阻塞中的最大时长，再取各目标间最小值，向上取整到秒作为 `Retry-After`。如两个可见部署分别还需 4 秒、11 秒，返回 4 秒。并发释放时间未知时省略，不使用未授权目标的时间。继续保留 BYOK 的 429 不打开全局熔断这一行为。

### 4.3 发送后换部署是单独的功能

默认保留既有同部署重试。可显式指定 `on_temporary_429 = "next_deployment"`。它与原部署等待重试互斥，不叠加两套循环。上线前必须全部满足以下条件。

- 第一批只开放静态密钥、无状态、相同协议、相同实际模型与请求编码、无副作用 hook、无在线扣款或预付账本的普通推理。复用 [错误分类器](../src/gateway_runtime/src/gateway/engine/upstream_error.rs)，同时要求上游契约明确该错误发生于生成前。仅凭尚未给客户端写字节无法证明可重放。
- 仅向确认独立限额域的下一目标发送。配置中必须声明并校验每个部署的账户配额归属，同账户的别名和多个 Key 默认一起排除。不同 ID 本身不能证明配额独立。限额域来源不清、永久欠费、BYOK、手选、强绑定、联邦、工具、状态资源和异步任务均不启用。
- 保存本次有序候选、已发送位图和已限流账户集合。旧尝试先归还 origin、部署许可及已证实未使用的 token，已消耗 RPM 不返还。按原顺序继续，每次重做权限、半开与配额准入。原账户遵守 Retry-After，独立账户可立即尝试。无可用目标时返回已保存的脱敏 429。
- 单一预算受 `1 + max_retries`、原响应头截止时间、首次 429 后 8 秒、实例级并行重试名额共同约束。发送前跳过不耗次数。客户端取消立即停止，禁止并发竞速。多层网关只在最终直连上游的一层启用。
- `Dispatch` 持有原路由和编码后的 body，每次发送按选定的路由获取 URL 和认证头。调用端使用成功目标解码，观测报告更新为实际发送的部署。仅在编码契约完全一致时共享原字节。账本接入要先支持幂等的供应商变更和尝试审计，确保一个逻辑请求最多结算一次。

## 5. 后续扩展边界

**Portal 和简写。** 本地 TOML 先跑通。Portal 在 `models[].routing` 使用版本化策略名，复用现有 `upstreams` 的模型引用与权重，按上游模型 ID 编写分层，展开到稳定的 `portal.route.*` ID。继续执行每组 16 条限制、公开模型计费锚点、provider 共享额度及运行时禁用检查。旧节点有严格字段校验，需先升级节点，再按版本下发。简写可引用命名策略，但不得自动把多个同名模型合并。

**会话与状态。** 持久强绑定继续使用原有 store 与版本迁移。另增可选的实例内软亲和，键为已认证租户、凭据身份、入口、公开模型与会话 ID 的带密钥摘要。使用有界 LRU 和空闲 TTL，只在成功后写入。优先级限于当前层，主池恢复后不因备用缓存而滞留。亲和目标失败则去重后继续。没有可信身份时禁用。Responses 资源 ID、会话续接、WebSocket 和工具轮次继续走原目标归属，无法确定归属时拒绝切换。

**性能与成本。** 优先用分层配置表达保底容量、按量溢出及价格偏好。后续单独试验延迟策略，按部署版本、协议和流式类型分桶。只采集已有解码器能识别的上游首 token 时间，分开记录响应头时间和首字节。冷启动或样本过期回到静态权重，保留少量同层探索流量，限制调整幅度。先离线回放对比 P95、错误率和每成功请求成本。费用排序必须有同币种价格与可信输入、输出估计，缺价不视为免费，租户价不能代替供应商成本。

**多实例。** 首版只保证一个 Resources 实例内共享配额和熔断。多个进程各配足额会放大上限。初期将同一账户预算静态分片，确保总和不超额，后续再设计控制面租约。禁止请求热路径同步访问中心数据库。多机限流、会话缓存共享和强一致计费分别评审。

## 6. 实施与验收

| 交付 | 代码落点 | 合入条件 |
|---|---|---|
| 1. 编译和排序 | `governance/routing/{config,execution,tiered}.rs`、`extensions/plugin.rs` | 新配置可检查，旧配置、插件和固定路径输出不变。非法配置整代拒绝。新选择器与插件同名时显式报错 |
| 2a. 原生调度插件 | `governance/routing/{policy,execution}.rs`、`extensions/plugin.rs` | 旧 API 不变，新接口可按授权分流、删减候选、拒绝请求和缩小重试预算。非法计划零发送 |
| 2b. 准入和观测 | `governance/routing/execution.rs`、`gateway/engine/{mod,inference_retry}.rs`、`observability/{metrics,reports}.rs` | 首版可灰度。单请求单目标发送，旧重试显式启用时只重入原目标。每一次溢出都可定位原因，插件反馈不阻塞请求 |
| 3. 独立账户限流切换 | `gateway/engine/{mod,inference_retry,upstream_error,admission}.rs`、`src/core/tests/gateway.rs` | 双 mock 校验实际发出次数、请求体、认证头、目标归属、计量和取消。没有可靠限额域就保持关闭 |
| 4. 控制面与优化 | `config/{catalog,simplified}.rs`、`extensions/javascript/`、`governance/routing/binding_cache.rs`、`observability/otel/` | QuickJS 调度、Portal 版本兼容、软亲和、动态算法各自独立上线。每项可以单独恢复静态策略 |

### 可观测性

沿用已有 deployment 发送、失败、拒绝和在途指标。建议新增以下低基数维度。每个指标只承载自己的标签，禁止在指标中加入请求 ID、任意模型名、租户、URL 或 Key。

- `restai_routing_decisions_total{strategy,tier,result}` 每个逻辑请求一次，未选中时 tier 为 `none`。另计 `restai_routing_skips_total{reason}`，原因使用固定枚举，区分熔断、部署并发、账户并发、origin、RPM、TPM 和权限。
- `restai_routing_attempts_total{kind,outcome}` 按实际发送计，区分首次、原目标重试和跨部署重试。`restai_routing_duration_seconds` 只量选择与准入，不混入上游耗时。按发送次数除以逻辑请求数观察重试放大。
- 内部采样记录包含快照版本、策略、命中层、跳过原因计数、最终部署、已发送次数和结束阶段。示例为 `tier=1 skipped={quota_busy:3} selected=d attempts=1`，首层编号为 0。使用已有有界报告通道，禁止记录正文、原始会话 ID 或认证头。客户端只返回协议错误和必要等待提示。
- readiness 延续“每组至少一个非熔断目标”的判据。主池全熔断但备池正常时另发降级告警。高并发占满不触发节点摘除。

### 验收矩阵

| 用例 | 可判断的通过条件 |
|---|---|
| 静态分布 | 固定种子 100,000 次，A/B/C 比例与 60%/30%/10% 各差不超过 1 个百分点，D 严格为零。A 停用后 B/C 接近 75%/25%。交换数组顺序复测 |
| 容量竞争 | A/B/C 共用并发 2 的 quota，D 独立并发 1。保持前三个请求的 SSE 未结束，第 3 个进入 D，第 4 个 503。取消后所有可逆计数恢复，实际发送恰好 3 次 |
| 失败与恢复 | 全部明确限流时校验 429 与最早恢复时间。普通熔断和满载混合返回 503。并发半开只放一条探针，取消不会卡死，旧成功不会清掉新冷却 |
| 策略边界 | 无权候选不获流量、不泄露等待时间。参数错误、手动覆盖、未知模型、禁用组合和插件冲突分别验证。固定与旧强绑定不被改写，BYOK 429 不产生共享债务 |
| 重放边界 | 超时、5xx、流式首事件后断流、客户端取消、持久额度错误均零额外发送。后续开启跨部署模式时，明确临时 429 最多尝试每个独立域一次，截止后立即停止 |
| 重载与兼容 | CLI 多 worker 和 embed 同测。改权重保留已用额度，旧流持有旧代。变更受限的账户额度或绑定关系遵守 StateBank 原限制。失败代不污染已发布配置 |
| 性能 | 1、4、16、64 个候选分别测首选成功、末位成功及全拒绝。单独记录排序、准入 P50/P99 和分配次数。目标为暖态成功选择零堆分配、无新增全局锁或每 token 决策。与旧路径在同机同编译参数下比较 |

### 灰度和回滚

1. 先基于脱敏回放做只读影子排序，使用独立序号和随机状态。不调用真实准入、不消耗限额、不发第二次请求。影子结果只能验证排序，真实准入需 mock 并发测试。
2. 建议在独立节点组挑一个无状态模型试点，依次导入 1%、10%、50%、全部流量。共用供应商账户时预先拆分节点预算。每档至少覆盖一次高峰，比较同模型的成功率、首 token 延时、备池占比、每成功请求成本和发送放大。
3. 发现越权、重复发送、计量错配或主池可准入时异常溢出，立即回滚。建议性能停止线为持续 10 分钟 5xx 比对照组高 0.5 个百分点或 P95 首 token 延时上升 10%，上线前用真实基线校准，低流量样本不足时不自动放量。
4. 恢复上一份配置并显式 reload，保留 deployment 与 quota ID，不删除绑定库，不重置熔断或速率债务。已有流按旧快照结束。检查新请求版本、备池流量和结算记录。

### 回归验证

在仓库根目录运行以下命令。分流和额度测试覆盖主池正常、主目标满载和备池溢出。插件、限流切换和 SSE 集成测试使用本机 mock。

```sh
cargo test --offline --locked -p restai-gateway-runtime --features protocols --lib routing::
cargo test --offline --locked -p restai-gateway-runtime --features protocols --lib config::catalog::
cargo test --offline --locked -p restai-embed --features protocol-openai,javascript --test tiered --test routing_plugin --test routing_binding
cargo run --offline --locked -p restai -- --config src/core/examples/tiered-routing.toml --check
```

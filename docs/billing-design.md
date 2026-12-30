# RestAI 计费模块设计

评审稿 · 2026-12-23 · 基于 RestAI `e4b6580` 及当前工作区，联查 `restai-portal` 工作区（HEAD `c6471d1`）。设计基线和验收条件见第 1–10.3 节。[第 10.4 节](#104-首批实现和配置)说明只读试算，[第 10.5 节](#105-实际扣款与结算)说明正式扣款、迁移和恢复。[第 10.6 节](#106-结构化决策与音视频分项扣款)说明 Jev、Clairic 和音视频的本机预付。[第 10.7 节](#107-portal-分项结算与流式证据)说明 Portal 的计量协商和实际结算。[第 10.8 节](#108-unknown-自动对账与解冻)说明未决账单的补扣和解冻。

## 1. 建议与范围

**建议保留本机账本和 Portal 两种部署方式，把网关的计量和计价统一在 Rust 内核。** 每个上游模型按操作绑定一份版本化的计量规范（profile），说明哪些字段可信、哪些数量互相包含、如何证明请求费用上限和用量终态。每个公开模型单独绑定销售价。已有规范和规则能覆盖的新模型，只需发布配置。

以仓库的 [restai.toml](../restai.toml) 为例，`/v1/chat/completions` 和 `/v1/messages` 都能选择 `anthropic/claude-sonnet-5-6`，实际发往 Anthropic 的模型是 `claude-sonnet-5-6`。两条入口按同一公开模型查售价，按 Anthropic 原始响应读取用量。**同一份上游用量、同一份销售价，换客户端协议不改变金额。** 转码若改变了实际用量，则以实际用量为准。

| 评审项 | 建议的默认行为 |
|---|---|
| 计费对象 | 分开计算供应商成本与客户应付。BYOK 仅报告可验证的成本估算。平台出资请求在本机账本、Portal 中选一个入账 |
| 首期 | 用四类真实链路验收设计，分别是 Claude 双入口、Jev 结构化决策、DashScope 语音任务和异步视频。各类独立开放估价或扣款。文本还覆盖 OpenAI Chat / Responses、Gemini GenerateContent、DeepSeek、Qwen |
| 价格和规则 | 复用 v2 的整单上下文分档、v3 的多计量项及精确算术。新语义用新 profile 协商。只有现有报文表达不了的规则才升级协议 |
| 证据不足 | 发出前无法证明上限或缺少销售价，拒绝预付请求。可能已发出但无法证明实际费用，保留冻结并进入待核对。成本估算缺价时显示未知 |
| 本次边界 | 网关处理一次调用、一轮模型推理、一个会话或一个异步任务。跨节点余额、月累计、合同折扣、争议裁决归 Portal。支付、充值、发票、税费和外汇兑换不在本次范围 |

| 按模型查设计 | 关键差异 |
|---|---|
| [Jev 与 Clairic](#44-jev-与-clairic) | 共享状态、多问题、图片、实际模型版本、零价输出 |
| [音频模型](#45-音频模型) | 输入秒数、字符、音频 token、会话时间、音乐输出时长和音色首次使用 |
| [视频模型](#46-视频模型) | 输出秒数、输入与输出组合、参考视频、视频 token、部分完成和任务核销 |
| [其他模型](#43-检索媒体工具与会话) | 向量、重排、图片、工具及存储 |

第 2 节列出现状，第 3–8 节给出设计及兼容约束，第 9 节有[可复算的账单](#9-可复算样例)，第 10 节列出上线条件。

## 2. 现有实现与缺口

| 位置 | 已有能力 | 设计要补齐的部分 |
|---|---|---|
| [协议适配器](../src/kernel/src/protocol/adapter.rs)、[BillingRecord](../src/kernel/src/billing/usage.rs) | 在下游改写前读取上游 JSON / SSE，合并部分累计快照 | 保留字段的缺失语义、供应商方言、TTL 明细及终态依据。展示用的容错解析不能直接充当扣款证据 |
| [Pricing / CompiledPricing](../src/kernel/src/billing/pricing.rs) | v2 按 token 或媒体定价，有整单上下文分档、缓存写入档、上限计算 | 保留已有回退规则。v2 一条记录不能混合 token 与媒体，不能直接表达每个上下文档各有一套 TTL 写价 |
| [Plan / Measurement / Line](../src/kernel/src/billing/metering.rs) | v3 有计量项、条件费率、保底、步长、逐资产取整、预算和分项账单 | 条件只支持有限维度的等值匹配。通用计价器按组件取值，须在外层校验计量项集合，防止多出的收费项被忽略 |
| [RequestTicket](../src/gateway_runtime/src/gateway/engine/admission.rs)、[本机账本](../src/gateway_runtime/src/governance/access/accounting.rs) | 共用请求生命周期，本机有并发预留、额度块、异步日志及重启保护，另有语音、实时、视频证据 | 本机普通文本记录只存少数计数和价格版本，缺少重算混合 TTL 所需的完整明细。本机普通文本还需接入 v3 |
| [Portal](../src/gateway_runtime/src/governance/portal/mod.rs)、[多模态](../src/gateway_runtime/src/governance/portal/multimodal.rs)、[计量规范](../src/gateway_runtime/src/governance/portal/metering.rs) | 网关已有 v3 协商、每请求独占授信、带单位预算和幂等结算，部分媒体、WS 及异步任务已有专用路径 | 发布端、网关、实际协议适配器和部署配置须同时支持。仅凭目录里出现某协议不能开放预付 |
| [客户端 BillingLedger](../src/kernel/src/billing/ledger.rs)、[报告与插件](../README.md) | 客户端累计估价、BYOK 报告、`on_billing` 观测 | 不从客户端快照、JS 返回金额、采样日志或可能丢失的事件执行余额变更 |

优先消除三个会影响金额的差异。

1. [Anthropic 采集](../src/kernel/src/protocol/anthropic/billing.rs)已把普通输入、读缓存、写缓存合为总输入，目前只取写入总数。v2 和 Portal 的 `text_measurements` 都把默认写入与各 TTL 写入视为互斥数量。增加明细时必须同步拆掉总数中的已归属部分，见第 9 节。
2. [Responses 解析](../src/kernel/src/protocol/responses/response.rs)对部分兼容服务的 `cached > input` 会修正输入量。严格计量应从原始字段按已绑定的方言解析。不能根据两个数字的大小猜测总输入是否包含缓存。
3. Portal 的文本规范允许列出 Gemini Interactions，但 [Interactions 适配器](../src/kernel/src/protocol/interactions/mod.rs)明确拒绝付费上限检查。该协议可观测用量，直接作为上游仍不开放严格预付。协议转换到其他上游时重新检查实际出站请求。

## 3. 请求链路与模块职责

```mermaid
flowchart TD
    A[鉴权与路由] --> B[完成转码和请求改写]
    B --> C[绑定上游计量规范和价格版本]
    C --> D{平台预付}
    D -->|是| E[验证出站请求与费用上限]
    E --> F[本机或 Portal 冻结额度]
    F --> G[发送上游]
    D -->|否| G
    G --> H[采集原始用量和终态]
    H --> I[校验并保存原始计量事实]
    I --> J[按成本合同提取计量项并估价]
    I -->|有冻结| K[按销售合同提取计量项并计价]
    K --> L[记账或保留冻结待核对]
    H --> M[转换响应与客户端输出]
```

流式请求按事件采集，允许响应并行输出。图中“终态”指结算所需的最终证据，首个响应字节无需等待整笔账单。预留失败不发送上游，发出前取消走原冻结单释放。

| 归属 | 接口草案 | 责任 |
|---|---|---|
| `kernel::protocol` | `inspect(outbound, profile) → Bounds`，`observe(event) → EvidenceUpdate` | 复用 [inspect_metered](../src/kernel/src/protocol/metering.rs) 和现有解码器，提取实际模型、输出上限、可收费能力和用量。只解码一次 |
| `kernel::billing` | `normalize(profile, evidence) → UsageFacts`，`project(facts, plan) → Measurements`，`quote(plan, bounds) → ReservationQuote`，`rate(plan, measurements) → RatedUsage` | 复用现有计价内核。先保留完整事实，再按各自合同选取计量项、单位、分项、精确金额和上界。不持有余额、不取网络时间 |
| `gateway_runtime::gateway::engine` | `bind → admit → dispatched → observe → finish` | 复用请求票据。冻结前完成最后一次影响费用的变更。把实际供应商请求号、任务归属、取消和异常传给治理层 |
| `gateway_runtime::governance` | `reserve → finalize / hold / release` | 本机写独占日志，Portal 走既有 `resolve → grants → settle` 和持久重投。两者使用同一个计价结果 |
| `core`、`embed`、`client_embed` | 保留现有入口与 SDK 接口 | CLI 与 Embed 共用执行器。WASM 只能展示估算，不能签发授信或产生权威扣款 |

### 两份价格，一份用量证据

- **销售价**按可信账户合同、公开计费模型 `metering_model`、操作、币种、生效时间查找。无公开别名时沿用已授权的实际模型。路由切到同合同内另一部署不会引入另一份售价。
- **成本价**按供应商、计费区域、实际协议与操作、实际模型版本、渠道及服务等级匹配。按实际发出的尝试记录。价格表计算值标为估算，供应商对账差异单列。币种不同不直接计算毛利。
- **独立判定完整性**。合同约定统一输入价且总量可靠时，可以算出售价，即使供应商分模态成本未知。若无法排除合同外的收费能力，发出前拒绝。成本一侧缺价绝不触发销售价回退。

新增的 `UsageFacts` 只保存白名单内的原始计数、单位、来源、有效范围、是否为最终值及已知包含关系。同一笔 ASR 可以同时拥有音频时长、输入 token 和输出 token。成本价选择后两项，按秒销售的合同只选第一项。每个合同独立标记“收费、已含、零价、仅供核对、缺失”，任何无法解释的收费项均不能悄悄丢弃。**客户扣款、供应商成本、TPM 限额分别计算**，禁止把两份计量项相加后写回 token 配额。

## 4. 计量数据与协议映射

### 4.1 从原始字段得到可收费数量

每份 profile 固定协议、操作、适用模型能力、计数器含义、允许的证据来源、终态谓词、必需计量项、允许的维度及上界证明方法。别名和部署在配置发布时精确绑定。相同 OpenAI 请求格式下的 DeepSeek、通义千问、自建推理服务可绑定不同规范。

1. 累计快照只覆盖本次出现的字段。只有明确定义为增量且有稳定事件 ID 的来源才按去重后的增量相加。按供应商原始计数器检查回退，不能将补齐缓存明细后普通输入的减少误判为回退。
2. 区分 `缺失`、`明确为 0`、`不适用`。只有协议明确规定省略即零，或已证明该功能不可能发生，才允许补零。显式零价格仍需数量和终态证据。未知单价、未知数量、零费用分别展示。
3. 最终按互斥计量项出账。原始总数与细分都保留作校验。对重复 JSON 键、负数、非整数 token、溢出、计数器冲突、总分不平或未经授权的收费维度拒绝结算。原始数值验证在兼容性修正前执行。
4. v3 沿用 `Measurement { meter, quantity, unit, asset, dimensions, source, evidence }`。数量为十进制整数字符串，同一结算单元内 `(meter, asset)` 唯一。只接受 profile 声明的计量项集合，非收费明细进入独立审计字段。事件缺少必需计量项时不能调用计价器生成 FINAL。

### 4.2 文本、缓存与推理

| 上游及代表模型 | 计量口径 | 设计边界与依据 |
|---|---|---|
| OpenAI Chat，GPT 系列 | `prompt_tokens`、`completion_tokens` 为总量。读写缓存取 `prompt_tokens_details` 中已确认的子项 | 模态、推理明细只能在父项内拆分。上游 SSE 要求 `stream_options.include_usage=true`，不能只看 `[DONE]`。[仓库采集器](../src/kernel/src/protocol/openai/billing.rs) |
| OpenAI Responses | 读取 `input_tokens`、`output_tokens`，明细来自 `input_tokens_details`、`output_tokens_details`。支持显式写入的型号校验 `ttl_30m_tokens + ttl_12h_tokens = cache_write_tokens` | 缓存写入按 1,800 / 43,200 秒分别归属。已含在输出中的 `reasoning_tokens` 不再相加。[缓存写入](https://developers.openai.com/api/docs/guides/prompt-caching)与[推理用量](https://developers.openai.com/api/docs/guides/reasoning) |
| Anthropic Messages，Claude 系列 | `input_tokens` 是普通输入。加 `cache_read_input_tokens` 和 `cache_creation_input_tokens` 得总输入。明细从 `cache_creation` 取 5 分钟与 1 小时写入 | 同次请求允许两种 TTL，写入总数只校验一次。显式缓存控制需先扩展严格准入。[缓存字段](https://platform.claude.com/docs/en/build-with-claude/prompt-caching)与[定价维度](https://platform.claude.com/docs/en/about-claude/pricing) |
| Gemini GenerateContent | 输入为 `promptTokenCount + toolUsePromptTokenCount`，输出为 `candidatesTokenCount + thoughtsTokenCount`。缓存是提示输入的子集 | 有 `totalTokenCount` 时核对总和。区分工具提示 token 和独立搜索费。上下文分档基数由价目指定。[UsageMetadata](https://ai.google.dev/api/generate-content)与[内核实现](../src/kernel/src/protocol/gemini/billing.rs) |
| Gemini Interactions | 取 `usage` 或 `total_usage` 的累计数，输入加工具、输出加思考，忽略逐步 `step_usage` 的重复贡献 | 仅观测。后台任务、恢复和托管工具需要独立上界与归属证明。[采集实现](../src/kernel/src/protocol/interactions/response.rs) |
| DeepSeek 兼容 Chat | 用 `prompt_cache_hit_tokens`、`prompt_cache_miss_tokens` 核对 `prompt_tokens`。若同时有通用缓存字段，值须一致 | 新增方言，适配缓存命中与时段。兼容 Chat、Responses、Messages 分别验证。[字段](https://api-docs.deepseek.com/api/create-chat-completion/)与[定价](https://api-docs.deepseek.com/quick_start/pricing/) |
| 通义千问 Qwen 及其他兼容模型 | 按实际接入商声明的用量字段取值。支持按单次请求输入总量选择整单费率 | [百炼阶梯规则](https://help.aliyun.com/zh/model-studio/model-pricing)仅用于相应产品。仓库的 [Qwen 多入口示例](../restai.qwen-multiprotocol.toml) 不自动继承百炼价格。Kimi、GLM、自托管模型同理 |

统一输入恒等式为 `总输入 = 普通输入 + 缓存读 + 未分档写入 + Σ 各 TTL 写入`。按模态定价时分别验证文本、音频、图像、视频的等式。输出若需对推理单列价格，先从含推理的父项中扣除，再生成两个互斥项。仅有总量时，不能用可见文本反推推理数量。

### 4.3 检索、媒体、工具与会话

下表的“已有”指仓库有相应实现路径，具体模型仍需按路由、profile、账务后端和凭据模式核验。协议可转发、可估价、可预付是三项独立能力。

| 操作 | 收费单位及证据 | 已有路径与扩展 |
|---|---|---|
| Embeddings | 批内文本总输入 token，输出为 0。OpenAI 取 `usage.prompt_tokens`，Cohere 取 `meta.billed_units.input_tokens`，DashScope 需验证多个别名一致且只有文本 | [文本采集](../src/kernel/src/protocol/operations/retrieval_usage.rs)已有，Portal 文本路径限 OpenAI / Cohere。新增 DashScope 后再开放预付。图片单位、向量维数不折成文本 token |
| Rerank | 搜索单位或输入 token，按模型合同二选一。Cohere [v1 示例](https://docs.cohere.com/v1/reference/rerank)有 `search_units`，[v2 示例](https://docs.cohere.com/v2/reference/rerank)有 `input_tokens`。[百炼](https://help.aliyun.com/zh/model-studio/text-rerank-api)可返回 `usage.total_tokens` | 拟分别增加搜索单位和纯 token 规范。只有响应字段与计价单位吻合才结算。不能从 `top_n`、文档数或 token 猜搜索单位 |
| 图像生成、编辑 | 按实际返回张数、逐张宽×高像素，或按输入文本、输入图像、输出图像 token | 已有 `image-count-v1`、`image-pixels-v1`、`modality-tokens-v1`。同一产出选一种口径。按像素收费时没有[可验证的图片头](../src/gateway_runtime/src/governance/portal/image_evidence.rs)就待核对，不能以请求尺寸代替 |
| TTS、ASR、翻译 | 字符、音频时长或分模态 token。HTTP 字符档要求可验证文本和成功音频，DashScope WS 取输入结束后的供应商累计终值 | 已有 [语音计量](../src/kernel/src/billing/speech.rs) 和 HTTP / WS 专用规范。计字符须明确 Unicode 标量或厂商规则。秒精确转毫秒，不能用文件字节数、连接时长推算。按 token 的型号单独绑定，[百炼用量分类](https://help.aliyun.com/zh/model-studio/model-usage-statistics) |
| Realtime、Responses WS、Gemini Live | 文本、音频、图像、视频分别计算普通输入、缓存读、输出，共 12 项 | 已有 `realtime-tokens-v1`。每次响应按 ID 去重，累计型会话按最终快照，不把多次快照相加。沿用现有回合及转写限制，[WS 状态机](../src/gateway_runtime/src/gateway/engine/websocket/meter.rs) |
| GPT-Live、Live Interactions | 有按活跃时间、待机时间计价的产品，另行调用的后端模型单独计量。[OpenAI 语音用量](https://developers.openai.com/api/docs/guides/voice-latency-cost) | GPT-Live 在 Portal 下保留 BYOK 限制。后续需独立时长证据、上限与生命周期。Live Interactions 不能直接复用 Gemini Live 计量 |
| 视频与异步生成 | 完成的资源数、每个资源的实际时长、分辨率和音轨，条件取决于合同 | 复用[本机视频账本](../src/gateway_runtime/src/governance/access/accounting/video.rs)和 [Portal 任务接入](../src/gateway_runtime/src/gateway/engine/operations.rs)。仓库中的旧视频接口按[兼容范围](protocol-recheck-2026-12-23.md)处理，新模型需单独验证 |
| 托管搜索、函数、MCP | 托管工具可按调用次数、搜索次数、固定 token 块或占用时间收费。普通函数定义和结果已计入上下文时不再加收 token | [MCP](../src/gateway_runtime/src/gateway/engine/server_tools.rs) 每轮模型调用独立结算。新增工具费必须有明确收费事件、去重 ID 和硬上限。工具声明、流式参数片段、重放均不算执行。[OpenAI 工具计费](https://developers.openai.com/api/docs/pricing) |
| 显式缓存存储、文件与资源 | 存储使用 token·小时或字节·时间，按创建、变更、释放事件积分。读缓存用量另计。[Gemini 价格说明](https://ai.google.dev/gemini-api/docs/pricing) | 拟由 Portal 按资源归属和时间窗口单独结算。没有可信释放时间、时长上限和续费机制时不开放预付。普通状态查询不重复收生成费 |

### 4.4 Jev 与 Clairic

**Jev 按一次 System One 请求计量。** [原生路由](../src/core/examples/typesafe.toml)使用 `POST /v1/systemone` 和 `typesafe-systemone`。JSON 与图片 multipart 使用相同的结算边界。一组 `state + questions` 触发一次调用，无论返回多少个 Choice、Score、Noul 或 Box。若业务显式拆成多次上游调用，每次独立记账。

| 事实 | Jev 规则 |
|---|---|
| 输入 | 以成功响应的 `usage.input_tokens` 为准。共享 state 只读一次，问题自身消耗已包含在总数内。文本和图片同 token 单价。不能按问题数乘 state，不能再加图片张数、选项数、概率分布或文件字节费。[官方定价](https://typesafe.ai/pricing) |
| 输出 | 保留真实 `usage.output_tokens`，当前官方成本价为 0。收费数量与运行统计分开。输出缺失不同于输出为零，严格档要求两个字段完整。[System One API](https://docs.typesafe.ai/api/system-one.md) |
| 模型与价格 | 同时记请求别名和响应 `model`。只有实际版本、端点和时间都符合时才应用供应商优惠。例如 `jev-1.16.0` 的限时优惠不能绑定到永久的 `jev-latest`，美国区域端点也有独立规则。版本或时间证据不明时只报告能确认的数量。[版本与区域规则](https://help.typesafe.ai/articles/5187202169-how-much-does-jev-cost) |
| 准入上限 | 分别验证整单 `state + 全部问题` 和单题 `state + 任一问题`。读取实际出站的长上下文开关，普通与长上下文使用各自的能力版本。图片按官方支持范围校验。上下文窗口、请求字节上限和可计费输入上限须分别核实。[模型限制](https://docs.typesafe.ai/models) |

[Jev 采集器](../src/kernel/src/protocol/operations/typesafe.rs)读取两个计数。本机 `jev` 分项合同仅允许输入费率，输出量参与额度核对。历史自定义估价和 `observability.operation_prices`、[BYOK](../src/core/examples/typesafe-byok.toml) 的成本核对保持独立。整单收费上限可验证时按第 10.6 节启用本机预付。Portal 还需单独协商协议与计量能力。

**Clairic / Clairic Flash 独立建档。** [现有实现](../src/kernel/src/protocol/operations/clairic.rs)兼容直接响应和 Workers AI 的 `result` 封装。最终输入总量已覆盖重复处理，`passes`、图片及文档拆分只供核对。禁止把 Jev 的共享状态公式、模型别名或请求约束套到 Clairic。两类结构化模型均不从回答内容反推费用。

### 4.5 音频模型

模型选择收费单位，HTTP、WS 和桥接只决定如何获取证据。下表中的百炼型号以[对应模型计费表](https://help.aliyun.com/zh/model-studio/model-pricing)为依据，匹配时还需区分版本和区域。

| 任务和代表模型 | 成本计量 | 预留与最终证据 |
|---|---|---|
| 语音识别 Paraformer | 输入音频秒数，输出文字不再计价 | 以采样率、声道、样本数或可验证的容器时长限制输入。按最终供应商时长结算。若合同按声道收费，必须明确是否已包含声道倍数 |
| Qwen Audio ASR Flash Message | 输入与输出 token。允许另有按秒的销售合同 | 既要核对 token 总分和，又要单独验证时长。[仓库 WS 示例](../src/core/examples/speech-websocket-billing.toml)中的秒价是演示售价。终态只有 token 时不能按秒扣款，只有秒数时不能估算 token 成本 |
| CosyVoice、Qwen3 TTS Flash | 输入计费字符，输出音频不计。部分型号按汉字 2、其他字符 1，SSML 标记排除 | 固定计数规范版本，优先使用供应商最终字符数。不能把 UTF-8 字节数或通用 Unicode 标量数当作所有型号的收费字符数 |
| Qwen Audio 3.1 TTS Flash、分模态语音生成 | 按模型价目分别收输入和输出 token | 证据只有音频文件时不能由码率猜 token。若实际确有按时长售卖的合同，另行验证生成音频时长 |
| Realtime、语音到语音、同传 | 按各模态输入、缓存读、输出，或按会话活跃与待机时间。独立转写可能有额外费用 | 限制会话总量、时长及并发回合。由供应商事件确认转写是否独立收费。父项已含转写或输出音频时不追加同一费用 |
| 音乐、音效生成，例如 Fun-Music | 按合同取成功输出音频时长、成品数或生成次数 | 时长价复用 `audio.output.duration`，多首逐资产核对。生成重试、下载和重复回调不重复计同一成品。音乐任务适配器待新增 |
| 音色设计、克隆及首次使用 | 有按创建成功的音色个数收费的产品，也有首次合成时另收复刻费的产品 | 生命周期事件与合成字符费分开。以供应商账户、音色版本、收费事件作唯一键。首次使用需原子占位、确认或待核对，未知时阻止第二次收取。跨节点由中心维护 |

**语音桥接只开一笔。** 例如 `openai-speech → dashscope-tts-ws`，按一个上游 task 核销。请求入口、音频转码、分句和下游分块都不额外计次。[Speech Meter](../src/kernel/src/billing/speech.rs) 已对时长和字符累计快照去重，ASR 心跳不算结束，TTS 需在输入结束后取得任务终值。按 token 结算时，第 10.6 节的实现把已校验的终态输入和输出量写入完成记录。

本机语音以秒或字符记录，v3 时长以毫秒记录。保留原始精度，按目标合同取整一次。每分钟报价的 `per=60000` 与每整分钟起收的 `quantum=60000` 是两个独立参数。对有静音检测的服务，必须区分提交时长、识别到的人声时长和供应商收费时长。

### 4.6 视频模型

**先区分实际输入时长、成片时长和计费时长。** 设 `I` 为合同覆盖的全部输入视频时长，`O` 为成功生成的输出时长，`D` 为厂商计费时长。按秒方案只选用一种计算口径，不能把 `D` 和它包含的 `I、O` 重复计费。下表中的新增厂商规则供适配设计使用，当前仓库没有这些型号的完整预付链路。

| 场景 | 要保存和校验的事实 | 计价与上界 |
|---|---|---|
| 现有 OpenAI / Veo 兼容任务 | 任务归属、完成状态、资源数、秒数、规格、音轨策略。按现有[视频报价与终态](../src/kernel/src/billing/video.rs)区分供应商证据要求 | 同档且每条同长时，按成功条数乘每条秒数。现有专用核销路径保留。新模型不能直接继承按请求秒数回填的例外 |
| [万相 3.0](https://help.aliyun.com/zh/model-studio/wan3-video-generation-api-reference) | 核对 `usage.input_video_duration`、`output_video_duration`、`duration`、`SR`、`video_count`。Prime 还要取 `served_model` | 同价时 `D = I + O`，上界为 `Imax + Omax`。供应商降级时成本按实际型号，销售价是否随降级调整由冻结时合同规定。未授权的实际型号不得自动套价 |
| [可灵 4.0 全能参考](https://help.aliyun.com/zh/model-studio/kling-video-generation-api-reference/) | 核对 `reference_type`、输入及输出时长、`duration`、`audio`、`SR`。素材类型区分图片参考和视频参考 | 无视频输入时 `D = O`。有视频输入时 `D = max(I, O) + O`，按同一公式代入两个上限预留。按有无参考视频选价，不能仅用 `I = 0` 推断参考类型 |
| [HappyWan、MiniMax 视频](https://help.aliyun.com/zh/model-studio/model-pricing) | 输入和输出可有不同费率，部分模型还需输入图片张数。分清哪些输入已包含在基础价内 | `输入秒费 + 输出秒费 + 合同声明的输入图片费`。若一份参考素材生成多条输出，按合同规定的任务或资源范围计输入，不能默认每条都重复收 |
| [Seedance 按 token 结算的任务](https://docs.volcengine.com/docs/ark/get-video-generation-task-api?lang=zh) | 任务终态的 `usage.completion_tokens` 为视频生成用量，`total_tokens` 只核对。另有工具用量时按合同独立判定 | 某些型号已经在返回值中应用最低计费量。保存为供应商计费量，原始渲染量未知时留空。不得再叠加保底、时长费或用宽高和帧数反推实扣 |
| [Gemini Omni 视频生成与编辑](https://ai.google.dev/gemini-api/docs/pricing#gemini-omni-1.2-flash) | 分开保存输入及文本、视频输出 token，确认思考与内嵌音轨的包含关系 | 对应模型按 token 价结算。每秒参考成本仅供估算，缺少可验证的输出拆分或上限时不开放预付。不能复用旧 Veo 按秒任务 |
| 视频理解、抽帧、转录 | 输入可能包含视频帧、独立音轨和字幕，输出可能只有文字 | 依据供应商模态细分选择视频输入 token、音频输入 token、帧或时长。抽帧张数只有在合同明确按图像收费且可证明时才计费，不生成视频输出收费项 |

**异步任务的核销粒度。** 一次提交建立一个 `billing_id`，其下记录稳定的 `task_id + asset_id`。同一成品的预览、带水印版本和下载地址刷新共用成品身份。部分成功时，仅在供应商已宣布任务终止、列明全部成品和失败部分的计费规则时核销。若仍可能继续出片，继续冻结。已终止但费用不确定则整笔进入 UNKNOWN，避免先释放余额再发现有额外费用。显式发起续写、重混、超分辨率或配音时创建子账单，引用原任务，不重收原生成费。

新适配器保留原始十进制秒数，按合同精度校验总分关系，再转换为计量单位。已返回计费时长时，公式用于交叉检查，不能用本地计算覆盖矛盾的证据。带参考视频却无法验证其时长上限时，不能只按最大输出秒数冻结。只有文件链接且供应商不返回计量结果时，须有已授权、有大小和时长限制的资源验证路径，禁止随意下载请求中的 URL。

## 5. 价格规则与执行顺序

### 5.1 绑定和发布

一条价格版本包含用途（销售或成本）、适用对象、生效区间 `[from, to)`、币种、profile、计价方案、上限、价格来源与审批记录。以下是拟议的绑定层示意，**不能直接加入当前 TOML**。第 9 节给出其中的计价方案。

```toml
[[billing.bindings]]
purpose = "sale"
contract = "standard"
metering_model = "anthropic/claude-sonnet-5-6"
operation = "generate"
currency = "USD"
valid_from = "2026-12-01T00:00:00Z"
price_version = "17"
plan = "demo-text-17"

[[billing.profiles]]
provider = "anthropic"
protocol = "anthropic"
upstream_model = "claude-sonnet-5-6"
operation = "generate"
profile = "anthropic-text-ttl-v1"
max_input_tokens = 10000
max_output_tokens = 1000
```

这些上限只用于演示。生产值必须来自经过验证的模型上限或能强制执行的路由限制。部署者填写的数字本身不构成证明。Portal 部署以中心发布的合同和价目为准，本机模式才读取本地销售价。

1. **确定合同与模型**。先用认证身份查合同，匹配公开模型、操作和币种。专属合同优先，只有显式允许继承才使用默认合同。上游按实际部署匹配 profile 和成本价。没有模糊模型名前缀或跨供应商兜底。
2. **锁定版本**。用可信准入时间选择生效版本。同优先级重叠、同版本内容变化、profile 不匹配均阻止发布。请求、会话、任务在冻结时保存版本和快照引用，重载及异步完成后仍用原版本。时段价明确时区、节假日日历版本和计费时点，供应商时点不明则成本标估算。
3. **确定价格分支**。先看区域、在线或 Batch、服务等级，再按最终输入等约定基数选上下文档。请求等级可能与实际等级不一致时冻结所有可达等级的最大金额，按供应商确认的等级结算。普通 SSE、数组输入、网关合批不自动享受 Batch 价。
4. **逐项计价**。仅匹配 profile 允许的维度，例如 TTL、分辨率、质量、音轨。每项必须唯一命中。禁止用一个空条件与特定条件争抢同一档。禁止运行任意脚本读写余额。运营配置须经过校验、试算、审核和不可变版本发布。
5. **中心折扣与入账**。本机只使用显式发布的价格。Portal 继续负责跨请求累计和账户权益。默认优惠互斥，不因同一条件重复打折。任何可能加价的条件必须在冻结前纳入上限。

### 5.2 规则表达能力

| 场景 | 计算规则 | 实施方式 |
|---|---|---|
| 输入、输出、缓存读写、分模态差价 | 每个互斥数量乘各自单价再求和。价格基数 `per` 可为 1、千、万、百万 | 简单 token 沿用 v2。v3 用 `components` 和 `rates[].when`。同一 meter 只设一个组件 |
| 长上下文整单分档 | 依次取首个 `basis ≤ up_to` 的档，最后一档无上界。该请求所有适用输入与输出用同一档 | v2 已支持按总输入选档。各档的缓存写价不同、基数不同或需与多模态组合时，采用下述扩展 |
| 单次分段累进 | 每段数量为 `max(0, min(q, end) - start)`，逐段计价再求和 | 拟扩展。需显式指定单一累计量和分段边界，不能把整单档误作累进。跨多个 meter 共用额度时须另定分摊顺序 |
| 按次、按任务、固定费加用量 | 以合同规定的成功调用、完成资产或实际执行为单位。固定费与变量费是不同组件 | 新增请求、工具调用、搜索单位时升级计量项字典和两端校验。一条有上限的调用费可与 token 费组合 |
| 逐资源保底、步长、规格差价 | 先确定计价范围，再取整。按分钟报价可按毫秒比例收费，也可按整分钟向上取整，取决于 `quantum` | v3 `scope=asset` 逐资源结算，`scope=request` 汇总后结算且必须命中同一费率。超过 `maximum` 报异常，绝不截断后收费 |
| 月用量阶梯、免费额度、套餐 | 月累计在 Portal 事务内按合同规定的账户、产品、时区和结算顺序更新。已有 v2 月阶梯按请求切档，不追溯重算 | v2 沿用未折扣预留和申报。v3 不套用 v2 折扣例外。新套餐若要保证实时可用额度，须原子预占并在终态核销，首期不新增套餐账本 |

**组合规则的协议演进。** v3 仅等值条件，不把上下文长度伪装成 `resolution` 或 `mode`。后续拟协商 `billing_schema=4`，增加有界的 `branches[]`。每个分支带可核验的选择条件、上下文基数和完整子计划。先对可达分支分别求上界，互斥分支取最大值，可叠加组件求和。结算时上报决定选档的原始事实，由 Portal 复选并重算，不信任网关上报的档名。编译时检查区间无空洞、无重叠、最后一档开放、条件数量和所有算术边界。未协商成功的模型不下发。

### 5.3 金额精度

沿用 v3 内核的十进制字符串和 `10^-15` 货币单位整数（peta）。Rust 使用带溢出检查的整数及 [mul_div_ceil](../src/kernel/src/billing/metering.rs)，Portal 使用 BigInt。金额与大数量在线路上用字符串，避免浮点及 JS 整数精度损失。

```text
billable    = max(minimum, ceil(actual / quantum) × quantum)
line_peta   = ceil(billable × rate_peta / per)
charge_peta = Σ line_peta
local_quanta = ceil(charge_peta / 1_000_000)
```

v3 的 `minimum`、`maximum` 是步长整数倍。保底只作用于符合计费条件的组，缺证据不触发保底。可选的零数量项若不应收费，必须配置零保底。本机余额精度为 `10^-9`，整笔转一次 quanta，保存原始 peta 及舍入差额。Portal 以 peta 校验。展示货币小数位不参与结算。v2 继续用原编译器和舍入规则，不重新解释历史账单。

### 5.4 非聊天模型如何接入规则引擎

按**计量单位、证据来源、计费范围、计算方法**选择实现。新型号若只改变单价或上限，复用现有规范。改变字段含义需新建 profile。新增计量项、维度或跨字段运算才升级两端报文。

| 需求 | 现有能力 | 需要补充的契约 |
|---|---|---|
| Jev、结构化抽取 | v2 输入及零价输出可估算，v3 能表示 token | 绑定实际版本、输入总量及上限。图文合并 token 不冒充纯文本拆分。新规范可用独立的合并输入计量项 |
| 语音、音乐、图像、视频 | v3 已有 `text.input.characters`、`audio.input.duration`、`audio.output.duration`、`image.output.count`、`image.output.pixels`、`video.output.duration` 和各模态 token | 补足任务适配器、证据验证和 profile 协商。未满足现有 12 项规范时，不能简单补齐未知模态为 0 |
| 视频参考、混合输入、厂商保底 | 当前视频时长项只表示物理输出时长。v3 的 `actualQuantity` 无法区分厂商已处理的数量 | 拟新增 `video.input.duration`、`video.billable.duration`、`image.input.count`，区分实测数量与供应商计费数量。互斥选择合并或拆分方案。新增参考类型和实际服务型号作为受控条件 |
| 音色、OCR、文档解析、审核、重排 | 任务次数、成功页数、搜索单位与 token 没有通用换算关系 | 按需新增 `voice.creation.count`、`document.input.pages`、`request.success.count`、`rerank.search_units`。按页时以供应商确认的处理页为准，记录页范围和失败页处理方式。按次时定义成功事件与去重键 |

对视频组合公式，拟在 v4 中保留有限计算方法 `output_only`、`input_plus_output`、`max_input_output_plus_output` 和 `provider_billed`。绑定版本时指定原始字段、适用条件、作用范围和取整顺序。前 3 种对非负时长单调，准入与实算共用同一计算方法。最后一种必须提供可执行的供应商计费量上限。Portal 依据原始用量复核，不能仅收到一个无法解释的总金额。

## 6. 预留与结算

### 6.1 发送前

1. 完成身份验证、模型授权、路由、工具注入、转码和请求过滤。用最终上游请求检查实际模型、请求模式、输出上限、资产数量、可触发的额外费用。若冻结后还需改变这些条件，必须先释放未发送的预留并重新准入。
2. 输入使用可证明的模型上限或经过验证并可执行的更紧上限。输出使用实际生效且未超过模型限制的请求上限，否则按模型已验证上限处理，超限直接拒绝。分词预估、历史均值和用户自报数量不作为硬上限。托管工具必须能限制次数和结果规模。
3. v2 复用 `CompiledPricing::upper_bound`。v3 复用 `Plan::upper_bound` 与 `budget`，每个组件按最大数量和最高费率计算，逐资产组件还乘 `maxAssets`。同时检查金额、真实 token 预算、各单位预算与账户限额。保守多冻可以解释并退回，禁止单边缩减 Portal 授信。
4. 先保证有结算队列容量和可用账本，再冻结。Portal v3 每个结算单元独占一个 grant，核对账户、币种、价格版本、金额、token 和 `meter_budget`。本机继续使用独占日志与额度块。额度不足、账本不可写、能力协商失败时均不发送。

### 6.2 终态与异常

| 到达的事实 | 记录 | 资金动作 |
|---|---|---|
| 已冻结，能证明未发出 | `UNSENT` | 全额释放，实际费用为空 |
| 已发出，仍在生成或异步执行 | 处理中，保留关联标识 | 继续持有额度，不按进度扣款 |
| 有可信终态，数量和维度完整，金额未越界 | `FINAL` | 一次确认实际费用，释放剩余金额和未用配额。明确的零价或合同认可的零用量可以为零 |
| 已经或可能发出，超时、缺证据、冲突、越界或崩溃 | `UNKNOWN` | 实收为空，保留预留，记录原因并进入核对。严禁按零退款、按上限直接收费或超出冻结额追扣 |
| 待核对记录取得新证据 | 追加 `Resolution` | 引用原事件，按原价核销、部分释放或确认未收费。已入账记录如需冲正，另记调整分录 |

请求结果和计费结果独立。HTTP 失败、用户取消或模型输出截断均不自动决定金额。上游若给出了可验证的部分收费终态，按对应合同计量。若仅有失败码而无法证明确实免费，仍走 `UNKNOWN`。既有视频后端可沿用明确的拒绝退款合同。

### 6.3 不同调用方式的结算边界

| 路径 | 结算边界与防重 |
|---|---|
| JSON | 一次上游推理一笔。读取原始响应后再做客户可见的改写。客户端隐藏 usage、本地停词截断均不影响原始数量 |
| SSE | Chat 认空 `choices` 的最终 usage 块，Responses 读取 `response.completed` 或有完整用量的 `response.incomplete`，Anthropic 合并 `message_start` 与带结束原因的 `message_delta`，Gemini 校验结束标志和用量。终态信号与必需计数均须满足。断流时若仍缺证据则待核对 |
| WS | 沿用整会话授信。区分逐响应终值与会话累计值。重复 ID 同值忽略，冲突或无法归属则待核对。未闭合回合、未覆盖的输入和断线重连不得生成第二笔终值 |
| 异步任务 | 创建前持久化预留与幂等键，创建后绑定上游任务 ID、租户、凭据、部署和模型。轮询与回调竞争同一终态。仅恢复查询，不能因创建响应丢失重提交。查询、下载或删除不重复收生成费 |
| MCP 与重试 | 一个父请求可以有多轮实际推理，每轮单独预留和结算。下一轮余额不足时停止，已完成轮次保留。发送前跳过候选不计费。沿用[付费路由的重试限制](routing-scheduler.md)，不因增加账单 ID 就开启自动重放 |
| Batch 扩展 | 以任务 ID 和条目 ID 关联证据，逐条核销并汇总。供应商只给整批总量时仅允许整批同一账户、单一计价条件的合同，不按比例猜分到不同租户 |

### 6.4 调用方看到什么

保留原协议响应里的用量含义。发送前按现有错误映射区分参数或能力不支持（400）、余额不足（402）、未授权（403）、预算或限额耗尽（429）、账本不可用（503）。已经发出响应头时使用协议允许的流式错误或关闭连接，账务状态独立记录。客户端据此不能判断是否应重试生成。

建议在现有用量查询中按授权范围展示请求关联号、销售模型、价格版本、分项、冻结额、已入账金额和待核对原因。Portal 尚未确认的金额标为待入账。供应商成本、内部部署及原始证据只对获授权的运维或财务角色可见。无权读取其他账户记录的用户不能用请求号绕过归属检查。

## 7. 持久化、幂等和对账

以下为逻辑数据结构。优先扩展现有 WAL、用量记录和调整记录，不另建网关余额库。

| 对象 | 持久字段与约束 |
|---|---|
| 价格快照 | `purpose, model, currency, price_version, profile, plan, effective_at, digest`。同一价格身份与版本只允许一份内容，保留至其关联的记录均可完成重放和核对 |
| 预留 | `billing_id, parent_id, account_id, tenant_id, credential_id, grant_id, price_ref, bounds, reserved_peta, meter_budget`。分离公开模型与实际模型，保留本机 quanta |
| 上游尝试 | `billing_id, attempt_id, supplier_id, upstream_model, upstream_request_id, task_id, dispatched_at`。成本按尝试关联，客户费用按结算单元唯一 |
| 结算事件 | `event_id, billing_id, outcome, reason, measurements, evidence_ref, charge_peta, occurred_at`。通过版本化扩展保存计量明细。Portal 既有版本继续使用原字段，不能向严格旧接口塞入新字段 |
| 分项和核对记录 | 每行保留实际量、计费量、单位、条件、单价、基数、金额。调整保留原事件、证据、操作者、理由、金额、时间和唯一裁决号 |

**幂等有两层。** 账务投递复用现有事件身份，本机保留 `boot + sequence` 与 grant 关联，Portal 保留 `funded_event_id(boot, grant, sequence)`。同事件同内容只确认，内容变化拒绝并告警。重发结算不产生新事件。业务请求去重另用账户、凭据、操作、模型和客户端幂等键绑定请求摘要，键相同而内容不同则冲突。优先复用异步任务的现有机制，普通推理未实现持久化幂等时，客户端再次提交可能构成新调用。

**恢复粒度。** 本机快速模式在崩溃时可能只知道旧额度块敞口，需隔离未解释余额，不能虚构逐请求明细。需要逐笔恢复的新 profile 建议启用持久意图模式。本机需补充版本化意图记录，Portal 复用 [durable_request](../src/core/examples/portal.toml)。发送前意图落盘，终态落盘后进入可重投队列，已确认后才清理。仅有意图时按可能已发送处理。重启先恢复旧日志，不能以新价重算或因授信过期自动退款。

**对账与处置。** 按供应商请求号或任务号关联供应商用量、成本估算、销售账单。供应商仅提供汇总时按相同结算日、时区、模型、币种和单位比较，差额不自动摊给租户。Portal 复用已有裁决与审计事务。本机通用核销需新增只追加事件和并发版本检查。核对超时只告警，不能自动释放。证据中不保存 API Key、请求正文、提示词、工具参数、输出内容或媒体文件。

## 8. 一致性和运行指标

- 任意已完成销售账单均满足 `分项金额之和 = 折前声明额 ≤ 冻结额`。有中心折扣时另存折扣与实际入账明细，`净分项之和 = 实收额 ≤ 折前声明额`。无折扣时两者一致。
- 同一币种、同一精度下，每笔预留始终满足 `原冻结额 = 已扣 + 已释放 + 仍冻结`。未完成与待核对资金都属仍冻结，不能再次使用。token 和媒体预算分别守恒，账户日月预算按既有时区处理。
- 监测预付拒绝原因、缺价率、计量冲突、冻结与实收差额、UNKNOWN 笔数与金额及最老等待时长、WAL 积压、Portal 重投、对账差额和授信延迟。金额按币种分组。指标标签只使用受控枚举，租户、任务、请求 ID 留在有权限的查询中。
- 旧 v3 上限为每计划 32 个组件、每组件 64 条费率、每次 4,096 条测量。发布时校验最坏展开量可落入限制。编译和价格匹配随配置快照完成，普通流式增量不做全计划计价。新路径单测后单独压测授信往返和持久化成本。

## 9. 可复算样例

### 9.1 一次 Claude 请求同时命中缓存并写入两档

以下全部是演示价，不代表厂商报价。假设第 5 节的销售合同启用，客户从 OpenAI 兼容入口请求，最终 Anthropic 用量片段如下。

```json
{
  "usage": {
    "input_tokens": 1000,
    "cache_read_input_tokens": 6000,
    "cache_creation_input_tokens": 3000,
    "cache_creation": {
      "ephemeral_5m_input_tokens": 2000,
      "ephemeral_1h_input_tokens": 1000
    },
    "output_tokens": 500
  }
}
```

拟新增 `anthropic-text-ttl-v1`。先核对 `2000 + 1000 = 3000`，得到总输入 10,000，输出 500。若投影至旧 `BillingRecord`，`input_tokens=10000`、`cached_input_tokens=6000`、`cache_creation_input_tokens=0`，两档写入放入 `cache_write_ttls`。原始写入总数只留作校验。若合同区分 TTL 且实际写入大于零却缺少拆分，转待核对，不一律按短档或最高档扣款。

下面的 JSON 是现有 v3 计价器可读取的 **Plan**。新 profile 的供应商字段采集、严格准入和两端协商仍需实现。写入项使用 `asset`，每个 TTL 聚合为一个稳定标识。若用 `request`，同一次写入命中两种费率会被 v3 拒绝。

```json
{
  "schema": 3,
  "currency": "USD",
  "components": [
    {
      "id": "input", "meter": "text.input.uncached_tokens", "unit": "token",
      "scope": "request", "maxAssets": 1, "quantum": "1", "minimum": "0", "maximum": "10000",
      "rates": [{"when": {}, "amount": "2", "per": "1000000"}]
    },
    {
      "id": "read", "meter": "text.input.cache_read_tokens", "unit": "token",
      "scope": "request", "maxAssets": 1, "quantum": "1", "minimum": "0", "maximum": "10000",
      "rates": [{"when": {}, "amount": "0.2", "per": "1000000"}]
    },
    {
      "id": "write", "meter": "text.input.cache_write_tokens", "unit": "token",
      "scope": "asset", "maxAssets": 2, "quantum": "1", "minimum": "0", "maximum": "10000",
      "rates": [
        {"when": {"ttlSeconds": 300}, "amount": "2.5", "per": "1000000"},
        {"when": {"ttlSeconds": 3600}, "amount": "4", "per": "1000000"}
      ]
    },
    {
      "id": "output", "meter": "text.output.tokens", "unit": "token",
      "scope": "request", "maxAssets": 1, "quantum": "1", "minimum": "0", "maximum": "1000",
      "rates": [{"when": {}, "amount": "8", "per": "1000000"}]
    }
  ]
}
```

新 profile 对已证实的零写入也输出两档零量，避免旧转换器生成无 TTL 的 `default` 项。未分档写入若合法且统一定价，应改用统一写价方案。表中 `asset` 是 v3 计量身份，不表示实际创建了两个文件。

| 组件 | asset | 条件 | 实际量 = 计费量 | USD / 百万 token | 金额 USD |
|---|---|---|---:|---:|---:|
| input | request | 无 | 1,000 | 2 | 0.002 |
| read | request | 无 | 6,000 | 0.2 | 0.0012 |
| write | ttl-300 | 300 秒 | 2,000 | 2.5 | 0.005 |
| write | ttl-3600 | 3,600 秒 | 1,000 | 4 | 0.004 |
| output | request | 无 | 500 | 8 | 0.004 |
| **合计** | | | **10,500** | | **0.0162** |

v3 对四个组件独立求上界，写入按两个资产各取最高价。冻结 `0.02 + 0.002 + 2 × 0.04 + 0.008 = 0.11 USD`，token 预算为 41,000。本例无折扣，确认 `16,200,000,000,000 peta`，释放 **0.0938 USD**。预算是保守值，实际用量仍为 10,500 token。第 5 节假设的共享输入上限 10,000 若可强制执行，理论上可将冻结降至 `0.04 + 0.008 = 0.048 USD`，需双方共同支持共享上限才能启用。

### 9.2 两个容易混淆的边界

| 假设 | 正确计算 |
|---|---|
| 输入不超过 200,000 时每百万输入 / 输出为 2 / 8 USD，超过后为 4 / 12 USD，输出 1,000 | 整单模式下输入 200,000 为 0.408 USD，200,001 为 0.812004 USD。后者全部输入和输出均用第二档 |
| 两段音频各 8,200 毫秒，按整秒向上取整，每秒 0.5 USD | 按资产计费为 `(9 + 9) × 0.5 = 9 USD`，按请求汇总为 `17 × 0.5 = 8.5 USD`。可对照[共享算例](../src/kernel/tests/fixtures/metering-v3.json)中的时长计价 |

### 9.3 同一条 SSE 的三种结束方式

上游依次返回累计输出 10、25、25、40，输入用量已知。正常结束且 40 是可信终值时只计 40。客户端在 25 时断开，但网关仍在有界读取期间取得可信终值 40 时也计 40。若中断后只剩进度 25，记录已观察进度并进入 UNKNOWN，实收留空。回收进程不得把进度当作最终账单。

### 9.4 Jev 一份状态与三个问题

取[现有集成样本](../src/embed/tests/typesafe.rs)中的部门分类、紧急程度和退款判断。三个问题共用一份状态，响应的 `usage` 为 120 输入、12 输出。假设演示成本价每百万输入 0.05 USD、输出 0 USD。成本为 `120 × 0.05 / 1,000,000 = 0.000006 USD`。运行统计记录 132 token、3 个问题、1 次请求。既不乘 3，也不把 132 全按输入计价。BYOK 时客户平台余额不变。若模型返回 285 输入、20 输出且请求含图片，同价下为 0.00001425 USD，不再增加图片费。

### 9.5 一个音频任务的成本和售价

下表统一用演示价，单位为人民币元。第一行演示目标设计中同一笔任务的两个计价结果。

| 证据 | 成本 | 客户账单 |
|---|---|---|
| ASR 最终累计输入 180 token、输出 24 token，已核实收费时长 12 秒 | 每百万输入 4 元、输出 8 元，合计 `(180 × 4 + 24 × 8) / 1,000,000 = 0.000912` | 每秒 0.001 元，实收 0.012 元。若按 300 秒冻结 0.30 元，释放 0.288 元 |
| 同一 ASR 只有最终 token，缺少可靠时长 | 若 token 完整且终态可证，仍能估算 0.000912 元 | 按秒合同进入 UNKNOWN，不能按 token 改收。反过来只有可靠时长时，按秒可结算，成本未知 |
| TTS 输入“湖A9！”，厂商按汉字 2、其他字符 1 返回 5 个计费字符 | 假设每万字符 1 元，成本 0.0005 元。4 个 Unicode 标量、8 个 UTF-8 字节都不是该档的计费量 | 若约定每万厂商字符 2 元，实收 0.001 元。按字符收费时，合成时长不重复计费 |
| 音乐生成两首，实际 12.1 秒和 6.2 秒 | 假设按实际毫秒折算，每秒 0.02 元，成本 0.366 元 | 假设每首按整秒向上取整，单价相同，实收 `(13 + 7) × 0.02 = 0.40` 元 |

### 9.6 相同视频素材，不同收费合同

假设有 3 秒参考视频，生成 5 秒成片。输入上限 6 秒，输出上限 8 秒。为方便比较，时长档统一用每秒 0.50 元的演示价。下表各行是独立方案，不能叠加。

| 计价口径 | 预留金额（元） | 最终计费量 | 实收（元） | 释放（元） |
|---|---:|---|---:|---:|
| 仅输出时长 | 4.00 | 5 秒 | 2.50 | 1.50 |
| 万相 3.0 式输入加输出 | 7.00 | 3 + 5 = 8 秒 | 4.00 | 3.00 |
| 可灵 4.0 全能参考式，有视频输入 | 8.00 | max(3, 5) + 5 = 10 秒 | 5.00 | 3.00 |
| 视频 token，上限 30,000，每百万 50 元 | 1.50 | 终态返回已计费 20,000 token | 1.00 | 0.50 |

对照情形是没有输入视频。此时可灵示例走仅输出分支，计 5 秒，不能把零代入有参考视频的公式得到 10 秒。同一个异步任务先后由轮询和回调各返回一次相同成功结果，仍只入账一次。

## 10. 实施与验收

### 10.1 分期交付

| 阶段 | 交付内容 | 放量条件 |
|---|---|---|
| 0 · 只读比对 | 在现有解码路径旁生成新计量结果，复用已有协议样本。为每个已配置模型列出可观测、可估价、可预付及拒绝原因 | 不发第二次上游请求、不申请第二份 grant、不改余额。旧规则的数量和金额逐项一致，每条预期差异都有可回放样例 |
| 1 · 四类基线 | 统一采集用量，再按成本和销售合同分别选择计量项。Claude 双入口验证缓存，Jev 验证单次输入计价与版本，语音桥和 WS 验证成本与售价用不同单位，现有视频任务验证冻结与部分成功。其余文本协议按已验证子集启用 | JSON / SSE 同证据同价。Jev 先核对成本，不能因估价成功放开预付。音频的成本与售价可以独立判定。视频轮询、崩溃恢复和重复终态均不重复扣款 |
| 2 · 扩展模型 | 补齐本机与 Portal 能力差异。接入具备证据的音频 token、音乐输出时长、视频 token、纯文本 DashScope Embeddings 和 Rerank。按需推进 Jev 预付 | 每种操作有上游字段样本、可执行上界、终态测试及账单核对。不能证明的组合在发送前拒绝 |
| 3 · 新规则 | 按需扩展万相与可灵参考视频公式、混合输入、音色首次使用、搜索单位、工具费、服务等级、时段与上下文组合价、Batch、时长会话及跨请求资源。报文变化单独协商 v4 | 先有双端计价一致性、最坏上界证明和跨版本恢复验证，再开放相应模型 |

**部署顺序。** 先让两端能识别新版本并保留旧读写路径，再由网关显式上报支持的 `metering_profiles`，最后仅向匹配的节点发布新价。旧节点的协商回退仅用于原有合同，不能将含新费用的方案降为普通 token 价。先用测试账户单模型验证，再按租户放量。回滚只停止新准入并切回已验证版本，保留旧的价格快照、授信、WAL 和未决任务直至核销。

### 10.2 必测场景

| 测试层 | 用例与判定 |
|---|---|
| 协议与方言 | 同一原始响应经原生、跨协议、过滤器和下游隐藏 usage 后分项不变。Anthropic 混合 TTL、Responses 写入、DeepSeek 命中未命中相加、Gemini 工具和思考总数均须对平 |
| 结构化决策 | Jev 多问题、图片 multipart、长上下文开关、别名切换、区域及促销边界、零价输出与缺失输出。Clairic 多次处理不重复计入 |
| 音频与视频 | ASR 心跳和分句、中文与 SSML、同一音色首次并发使用、音乐多成品。视频含与不含参考、输入长于输出、相等和短于输出、模型降级、已含最低量、多资产部分成功 |
| 计价 | 阈值减一、等于阈值、阈值加一，最小单位、零费率、伪造维度、重复资产、不同舍入范围、极大值。对合法数量生成组合测试，满足 `rate ≤ upper_bound` 且两端每行和总额一致 |
| 流与任务 | 重复、乱序、部分更新、断流、最终用量缺失、WS 末帧重复、异步回调与轮询竞态。相同终值只入账一次，冲突需要核对 |
| 账务与恢复 | 同一账户并发冻结不透支，跨日未决资金不重用。发送前后崩溃、终态落盘后 ACK 丢失、重投冲突、日志损坏、重载换价、同一幂等键提交不同内容和 BYOK 零扣款 |
| 性能与兼容 | CLI / Embed 共用同一执行器。对比未启用计费、单纯观测、本机和 Portal 的首字节延迟、额外分配、授信等待和队列饱和行为。旧 WAL、旧 SDK 与旧价格固定样本继续可读 |

### 10.3 本次设计验证

已离线运行以下 10 组现有内核测试，共 85 项通过。

```sh
cargo test -p restai-kernel --locked --offline \
  --test metering --test metering_v3 --test portal_pricing \
  --test speech_billing --test video_billing --test retrieval_usage \
  --test typesafe --test clairic --test realtime --test speech_streaming
```

已核对两仓库的 `metering-v3.json` 样本一致。将第 9.1 节的示例按表中口径构造为五条 Measurement，分别传给当前 Rust 内核和本地 Portal 已构建的计价器。逐项结果、总价、冻结额及 token 预算一致。另测了零写入、未知 TTL 和将混合费率错误地按请求聚合。

第 9.4–9.6 节另用当前 Rust 内核核对两份 Jev 用量与五组音视频单项计价。对新增视频组合公式，按示例范围以 25 毫秒为步长检查两种参考状态和时长上界。此处验证的是公式及现有计价器，没有调用供应商、启动在线扣款或实现新增 profile。实际模型上线前仍需用获授权的供应商账单验证用量含义和价格版本。

### 10.4 首批实现和配置

本阶段交付[计价内核](../src/kernel/src/billing/rating.rs)、[网关试算](../src/gateway_runtime/src/observability/billing.rs)和[可校验示例](../src/core/examples/billing-preview.toml)。试算默认关闭。单独启用 `observability.billing` **不新增扣费或冻结**。`Pricing`、`operation_prices` 和 BYOK 的原有估价接口仍然可用。试算本身不扩展 Portal v3 白名单。未配置或未命中价目时，请求报告不输出 `billing_preview`。

#### 接入方式

1. 运行 `cargo run -p restai --locked --offline -- --config src/core/examples/billing-preview.toml --check` 检查样例。所有金额均为演示价。接入前按实际合同替换地址、模型、计量上限和价格。
2. 在现有配置中启用 `observability.enabled` 和 `observability.usage`，添加 `[[observability.billing]]`。用 `protocol`、`origin`、`model` 绑定固定上游。来源只含传输协议、主机和端口。每个组合最多一份绑定。重试后选择实际接受请求的部署。反向联邦和未解析的动态模型不套用静态试算价。
3. `cost` 和 `sale` 至少提供一项。可选 `sale_model` 限制售价适用的授权计费模型，默认与上游模型相同。模型不匹配时保留可用的成本试算。BYOK 永远省略售价。Jev 可以通过价目内的 `served_model` 固定响应中的实际版本。
4. 服务端通过 `observability.report_file` 读取 JSONL，Embed 通过 `telemetry::ReportQueue` 获取 `RequestReport`。每侧含 `status`、`profile`、`version`。成功时 `status = "estimated"`，附带 `currency`、`amount`、`upper_bound` 和逐项 `lines`。证据缺失、分项冲突、档位缺失或超出配置上限时，该侧为 `unknown`，不填金额。已有 `estimated_cost` 仍按旧价显示。报告可因队列满而丢弃，不能用于记账或按行累加任务扣款。

例如第 9.5 节中的 ASR 任务使用样例价目，成本侧会显示 `0.000912 CNY`，售价侧显示 `0.012 CNY`。若最后一帧只有可核实的 token，则仅成本有金额。实际冻结与释放仍由已启用的账本合同决定。

#### 计量配置速查

| profile | 必需计量项 | 证据约束 |
|---|---|---|
| `text-totals` | `usage.input.tokens`、`usage.output.tokens` | 统一输入价，不推断缓存命中比例。OpenAI Chat、Responses、Anthropic、Gemini、Interactions 可用 |
| `text-cached`、`deepseek` | `text.input.uncached_tokens`、`text.input.cache_read_tokens`、`text.output.tokens` | 前者要求明确读缓存，后者要求命中加未命中等于总输入。均不允许非零写入 |
| `text`、`anthropic-ttl`、`responses-ttl` | 在上行基础上增加 `text.input.cache_write_tokens` | 读写总量均须明确。分档写入要求 `scope = "asset"`、`maxAssets = 2`、最低量 0，两条费率的 `when.ttlSeconds` 分别为 300/3600 或 1800/43200 |
| `jev`、`clairic`、`embedding`、`rerank-tokens` | `usage.input.tokens` | 只计一次输入。Jev 仍须有输出计数。嵌入支持 OpenAI、Cohere、DashScope 的已验证文本子集。重排只接受明确的单一计费单位 |
| `search-units` | `rerank.search_units` | Cohere 原始 `meta.billed_units.search_units`，不从文档数推算 |
| `speech-tokens` | `usage.input.tokens`、`usage.output.tokens` | DashScope 语音桥和原生 WS 的任务结束事件，必须同时核实总数 |
| `asr-duration`、`tts-characters` | 分别为 `audio.input.duration`、`text.input.characters` | 时长统一为毫秒。DashScope 字符取供应商终态，HTTP 语音用现有已验证成功响应及输入字符规则 |
| `image-count`、`image-pixels` | 分别为 `image.output.count`、`image.output.pixels` | 按返回资产计数。像素取可验证的图像尺寸，不请求供应商返回的 URL |
| `modality-tokens` | text/audio/image/video 四类各有 `.input.uncached_tokens`、`.input.cache_read_tokens`、`.output.tokens` | 共 12 项。仅支持已有完整分类证据的 Chat、Gemini、图片和实时会话路径 |
| `video-duration` | `video.output.duration` | 已纳入本机任务账本的 OpenAI / Veo 完成结果，每个实际交付的成片一项。轮询报告只用于核对，同一任务可以被多次查询 |

价目版本为正整数，币种为 USD 或 CNY。组件的 `minimum`、`maximum`、`quantum` 和 `rates[].per` 使用十进制整数字符串，`rates[].amount` 使用十进制金额字符串。按 `scope` 对每份资产或整次请求向上取整，`maxAssets` 限制计量项数量。费率条件必须互斥，数量缺失时即使单价为零也不能试算。试算报告中的上界只用于核对。正式预付读取第 10.5 节的销售合同。

#### 接口与边界

- Rust 调用方可以使用 `restai_kernel::billing::rating::Tariff::compile` 和 `CompiledTariff::rate(UsageFacts)`。Embed 从 `restai_embed::billing_sdk::rating` 使用同一接口。只传入已验真的终态数据。兼容字段 `BillingRecord.provider_details` 与 `speech::Usage.terminal_tokens` 只用于本次请求，不序列化入旧记录。外部 Rust 调用方若用列出所有字段的结构体字面量，需要补齐新增字段或使用默认值。
- 音乐多成品 `audio-duration`、视频 `video-total`、`video-reference`、`video-tokens`、`video-mixed`、文档页数、音色创建和成功请求次数已有内核计价测试。第 10.6 节已将视频规则接入现有本机任务账本。其余规则仍需相应的上游适配器和资源去重机制。试算配置验证会拒绝未接通的组合。组合时长需提供输入、输出和供应商已计费毫秒值，参考视频公式还需明确是否含视频。详见[视频投影](../src/kernel/src/billing/rating/video.rs)。
- 试算沿用当前有界用量观测。启用媒体或重排试算的非流式操作会缓冲受限的响应体以读取证据。流式音视频不靠推测字节数估价。视频价目取自观测时的配置，原账本继续使用建单时的价格快照。回滚时移除新增的绑定即可。
- [内核样本](../src/kernel/tests/billing_profiles.rs)、[网关样本](../src/embed/tests/billing_profiles.rs)、[Jev BYOK](../src/embed/tests/typesafe/byok.rs) 和 [语音桥](../src/gateway_runtime/src/gateway/engine/speech_bridge/tests.rs) 均可离线运行。网关集成测试需要允许本地回环监听。

```sh
cargo test --offline --locked -p restai-kernel --test billing_profiles
cargo test --offline --locked -p restai-embed --test billing_profiles --test typesafe
cargo test --offline --locked -p restai-gateway-runtime --lib tts_preview
```

### 10.5 实际扣款与结算

[本机账本](../src/gateway_runtime/src/governance/access/accounting.rs)和 [Portal](../src/gateway_runtime/src/governance/portal/mod.rs) 仍然分别管理各自的资金。一次付费尝试只归一个账本。[计价合同](../src/kernel/src/billing/rating/contract.rs)在准入时选定，在终态核对用量、金额和预留上限。旧的独立定价入口已经移除，原 `Pricing::compile()` 和 `CompiledPricing::cost()` 接口调用同一内核。v2 兼容合同保留原来的上下文整单分档、独立缓存写入和媒体最低量规则。试算、日志和重投都没有申请第二笔预留的权限。

#### 本机迁移

1. 参考[完整配置](../src/core/examples/billing-settlement.toml)。保留原账户、密钥权限和 `access.accounting.journal` 路径。在原配置里将待迁移模型的 `[[access.accounting.models]]` 替换为 `[[access.accounting.tariffs]]`，其余模型可继续用旧格式。相同公开模型重复声明会在启动前报错。不要为迁移新建空账本或重置余额。
2. `model` 指授权的公开模型，`protocol` 指实际发往上游的协议。别名映射时填写 `upstream_model`，默认与 `model` 相同。网关在改写完成后检查实际模型、协议和请求选项。价目里的 `price.version` 使用新版本号。价格、绑定或能力上限改变后也要换版本。账本对同一模型和分项价版本的不同内容拒绝启动。
3. 配置可信的整请求 `max_input_tokens` 和 `max_output_tokens`。每个输入或输出分项的 `maximum` 须覆盖对应上限。普通分项设 `maxAssets = 1`，双 TTL 写入分项设为 2 并使用资产级舍入。资金预留按各分项的最坏情况求和，因此可能大于实际可同时消费的金额。请求声明更低输出上限时仍校验该上限，分项价的钱款预留保持保守。确保账户币种和单次可用授信足以覆盖。
4. 用 `--check` 校验配置，随后用测试账户验证流水。变更账务配置时先停止新请求、排空队列，再让新进程独占原日志。旧版记录缺少 `tariffs` 和 `rating` 时仍可回放。回滚价目时保留能读取新日志的程序及全部历史流水，不能假定旧二进制能读新格式。

继续使用 v2 的 `[[access.accounting.models]]` 时，修改价格或输入输出上限也要更换 `price_version`。若旧本机日志里同一模型、同一版本已有多份定义，历史请求仍用各自启动时的快照。复用该版本启动时，配置须与日志中该版本最后一次定义一致。冲突时启动失败，不追加新价目。

| 实际上游 | 可用于本机分项扣款的 profile |
|---|---|
| `openai` | `text-totals`、`text-cached`、`text`、`deepseek`、`modality-tokens` |
| `openai-responses` | `text-totals`、`text-cached`、`text`、`responses-ttl` |
| `anthropic` | `text-totals`、`text`、`anthropic-ttl` |
| `gemini` | `text-totals`、`text-cached`、`modality-tokens` |
| `openai-embeddings`、`cohere-embeddings`、`dashscope-embeddings` | `embedding`，固定上游模型，单条纯文本，输出上限填 0 |

按供应商实际能提供的字段选择 profile。缓存分项缺失时不能按零缓存结算。例价每百万输入、输出 token 分别为 1 和 4 USD，上限分别为 1,024 和 32 个 token。冻结 1,152,000 quanta。实际输入 3、输出 2 时，流水 `charge_peta = "11000000000"`，扣 11,000 quanta，释放 1,141,000 quanta。每个 peta 为 10⁻¹⁵ 货币单位，本机按整笔金额向上取整到 10⁻⁹ 货币单位，分项金额不单独转成 quanta。

#### 扣款与恢复规则

- **用量校验**适用于本机、PostgreSQL 和 Portal 的付费请求。即使使用 v2 且未启用自动对账，解析器标记为无效的用量也会保留为 `UNKNOWN`。例如输入 3、输出 2、总数 999 时，客户端仍可收到响应，账本保留预留，实收为空。
- **补充授信**按轮次处理金额和 Token 需求。大额申请失败后，后续小额申请按自身需求判断。冷账户或额度尚在补充时可能返回 `grant_not_ready`，此时请求尚未发往上游。
- **本机**在发送前失败时释放预留。发送后缺终态、关键证据不全或终值冲突时记为 `unknown` 并保留冻结，不再套用其他价格。终态一致时重复观察不产生第二笔费用。分项价把上限、必要证据和 `rating.statement.lines` 写入原有完成记录。记账及恢复均用该次启动的价格快照核对，按 `boot + sequence` 去重。相同身份内容冲突或复算金额不符时停止恢复，需核对原始日志。
- **Portal** 继续使用原 v2/v3 报文。v3 核对模型、版本、计量方案、分项预算、金额和 token 授信。双 TTL 分别占用自己的资产上限。结算投递沿用同一 `event_id`、用量和金额。持久模式在发送前记录意图，在确认前保留待投递流水。未收到确认时重投原事件，Portal 端须按事件身份去重。恢复时相同终态只投递一次，已确认事件不会因同内容重放再次排队。
- **语音、实时会话和视频**保留原有专用合同、单位和任务身份，复用内核金额运算。语音以输入完成后的可靠终值结算，视频按建单时的报价核验交付数量。查询与重复终态不会再建单扣款。普通 HTTP 请求的独立重发可能代表新调用，账务事件去重不提供跨请求的业务幂等。
- **能力边界**见第 4 节和第 10.6 节。BYOK 不申请平台授信。任何观测价都不会自动切换为正式售价。

外部 Rust 调用方若使用完整结构体字面量，需补 `AccountingConfig.tariffs` 和 `CompletionRecord.rating`，兼容默认值分别为 `Vec::new()` 和 `None`。对 `CompiledPricing` 做穷举匹配时需处理新增的 `Local` 和 `Portal` 变体。

[实际扣款测试](../src/embed/tests/access/settlement.rs)使用本机模拟上游、临时账本和模拟 Portal。可在允许回环监听的环境运行以下命令。

```sh
cargo run -p restai --locked --offline -- --config src/core/examples/billing-settlement.toml --check
cargo test --offline --locked --workspace --all-features --test access settlement
cargo test --offline --locked --workspace --all-features --test video_billing --test speech_billing
cargo test --offline --locked --workspace --all-features --no-fail-fast -- --test-threads=3
```

### 10.6 结构化决策与音视频分项扣款

[可校验的本机配置](../src/core/examples/billing-multimodal.toml)使用回环地址和演示价格。启用前须按销售合同填写价格，并从可信上游确认整单上限、终态字段、实际型号和失败退款条件。网关在发送前检查请求边界，收到结果后核对实际量。字节数、图片张数和文档个数无法推导 token 或 PDF 渲染页数。无法保证整单上限时，保留只读试算。

#### Jev 与 Clairic

使用固定上游的 `[[access.accounting.tariffs]]`，设置正数 `max_input_tokens`、`max_output_tokens` 以及必填的 `decision`。两者只配置 `usage.input.tokens`，终态必须同时返回输入和输出计数，若有 `total_tokens` 还要核对总和。输出用于日月额度和 TPM。可用 `price.served_model` 要求上游返回指定版本。版本不符或计数不完整时保留冻结。

| 协议及 profile | 准入约束 | 最终计量 |
|---|---|---|
| `typesafe-systemone` / `jev` | `max_request_bytes` 限制改写后的整单，`max_items` 限制问题数。`max_state_question_bytes` 对共享状态和每个带名称问题的紧凑 JSON 字节数之和逐题检查。`long_context` 必须与上游开关一致。图片需显式 opt-in，受 `max_images` 限制，资产与 multipart 文件一一对应 | 共享状态、多问题、图片合并为一次请求，按 `usage.input_tokens` 计一次 |
| `cloudflare-clairic` / `clairic` | Clairic 和 Flash 分别绑定模型。`max_request_bytes`、`max_items`、`max_images`、`max_documents` 限制整单、字段、内嵌图片和文档。图片与文档上限默认 0 | 直接响应或 Workers 的 `result.usage` 只能有一个用量来源。`passes`、图片及其他拆分不追加费用 |

例如 Jev 的三个问题共用一份状态，返回输入 120、输出 12，输入价为每百万 0.05 USD。账本记 132 个 token 的用量，实扣 6,000 quanta。缺输出不能将其填为零。独立重发普通 HTTP 请求会产生新的上游尝试。

#### 语音任务

同一条 `[[access.accounting.speech_models]]` 保留 `pricing` 的模型、原单位、`max_units`、币种和版本。选用同级 `tariff` 时去掉 `per_unit`，`minimum_units` 和 `billing_increment` 保持默认值，取整策略写入分项。新旧价格同时出现时拒绝启动。原生 DashScope WS 和 HTTP 语音桥均按一次任务结算，`speech.statement.lines` 保存明细。

| profile | 预留和终态 |
|---|---|
| `asr-duration` | 按 `audio.input.duration` 报价。最终识别秒数转为毫秒，核对已提交音频的时长下界。`maximum` 至少为 `max_units × 1000` |
| `tts-characters` | 按 `text.input.characters` 报价。取输入结束后的供应商最终字符数。`maximum` 至少覆盖 `max_units` |
| `speech-tokens` | 按 `usage.input.tokens`、`usage.output.tokens` 分别报价并合并扣款。两项上限之和用于 token 预留。只接受输入结束后 `task-finished` 中总分相符的三项计数，持久化输入和输出。允许没有时长或字符终值 |

进度帧和心跳不累加。秒价或字符价不收 token 费，也不把单位折成 token 额度。语音路由启用严格 TPM 需要 token 合同。使用 token 售价时保留原任务大小和时长限制。音乐多成品、音色创建和首次复刻收费仍需独立任务或生命周期证据。

#### 异步视频

沿用 `[[access.accounting.video_models]]`、任务归属、轮询路由和建单幂等键。`pricing.rates` 保留允许的分辨率和音轨组合。配置 `pricing.tariff.price` 后去掉所有 `per_second`。分项 `rates[].when` 按 `resolution` 和 `audio` 选档，必须覆盖每个允许的组合。可选 `pricing.tariff.max_input_ms` 指可信参考视频时长上限，默认 0。整单预留使用请求输出秒数和条数、已绑定的输入图片数以及适用的参考视频上限。视频 token 合同按分项上限预留。

目前只接入已有 OpenAI 兼容和 Veo 任务外壳。扩展字段读取成功终态的 `usage`，Veo 读取 `response.usage`。以下字段是本机适配约定，须先确认上游支持。时长使用整数秒或最多三位小数的十进制秒字符串，内部精确到毫秒。可选 `video_count`、`SR`、`audio` 和指定的 `served_model` 用于核对。没有新增其他厂商的原生接口。

| profile | 计量与校验 |
|---|---|
| `video-duration` | `video.output.duration` 按成功成片计量。支持多条同长输出，`scope = "asset"` 时每条独立取整。沿用原有 OpenAI 秒数及尺寸校验、Veo 固定时长规则 |
| `video-total` | 单条，读取 `input_video_duration`、`output_video_duration`、`duration`，核对 `D = I + O`，只收 `video.billable.duration` |
| `video-reference` | 单条，除三项时长外还须 `has_reference` 与请求一致。有参考视频时 `D = max(I, O) + O`，否则 `D = O`，仅按 D 计价。可用 `when.mode` 的 `reference` 和 `standard` 分别指定两档价格 |
| `video-mixed` | 单条，输入与输出时长分别计价。`input_image_count` 与请求核对，形成 `image.input.count` 分项。未使用的输入仍须报告零 |
| `video-tokens` | 单条，`completion_tokens` 为供应商计费量，`total_tokens` 若存在须相等。`video.output.tokens` 使用 `minimum = "0"`、`quantum = "1"`，不重复保底。原始渲染量未知，明细仅列计费量 |

建单时保存价格、输入边界和任务身份。相同幂等键及内容重放会返回原任务。异步视频的 TPM 在发出时按上限占用，轮询不消耗新 token，账户日月额度在终态按真实用量核销。缺少必要证据时保持冻结，后续轮询可补齐缺项。终态中已记录的成片时长、数量和用量不可改写。人工确认正额费用但没有 token 证据时保守耗用已冻结的 token。`VideoJob.statement` 和原有 `charge_peta` 可用于核对。

#### 升级与回归

- 同一语音路由和模型、同一视频后端和模型的分项合同发生变更时，更新 `price_version` 和分项 `version`，两者必须一致。账本重放用原启动价格和任务证据复算。原有单价、无分项的历史事件和在途旧任务仍按原合同处理。
- 外部 Rust 结构体字面量需补齐 `FundedTariff.decision`、`SpeechModelConfig.tariff`、`SpeechEvidence.statement`、`VideoPricing.tariff`、`VideoQuote.sale`、`VideoResult.usage`、`VideoJob.statement` 和 `VideoJob.reserved_tokens`。旧配置对应值为 `None` 或 0。
- 本节配置用于本机账本。Portal 价格按下一节独立发布，未支持的模型不能借用普通文本合同。既有试算、BYOK 和日志均不产生第二笔扣款。

[决策模型测试](../src/embed/tests/access/decisions.rs)、[语音桥测试](../src/gateway_runtime/src/gateway/engine/speech_bridge/tests/billing_tests.rs)、[原生 WS 测试](../src/gateway_runtime/src/gateway/engine/speech_websocket/tests.rs)、[视频公式测试](../src/kernel/tests/video_billing.rs)和[异步账本测试](../src/embed/tests/video_billing/itemized.rs)使用模拟响应和临时日志。

```sh
cargo run -p restai --locked --offline -- --config src/core/examples/billing-multimodal.toml --check
cargo test --offline --locked --workspace --all-features --test access settlement::decisions
cargo test --offline --locked --workspace --all-features --lib itemized_
cargo test --offline --locked --workspace --all-features --test video_billing
```

### 10.7 Portal 分项结算与流式证据

#### 部署及兼容

1. 先升级同级 `restai-portal`，执行新增迁移 `20261223000100_task_metering`。旧任务的 `GatewayTask.metering` 为空，沿用原核销逻辑。新任务写入受限的不可变快照，不保存请求正文、媒体或密钥。
2. 网关配置 `portal.durable_request = true`，指定独占的持久日志。新节点以 `billing_schema: 3`、`metering_profiles` 显式声明支持的规范。若旧服务因严格枚举返回 400，先按原 11 项重试，保留委派参数，再沿用旧版协商顺序。降级只用于查询能力。未经协商的新增合同、缺失上限或协议不符均不发出付费请求。
3. 在 Portal 模型市场为具体的上游协议发布 `unit=multi_meter`、`meteringProfile` 及 `meteredPlan`。模板价格和上限均需按供应商合同核实。上游必须能保证单次用量上界。新增规范使用 `scope=request`、`maxAssets=1`，单独设置每项 `maximum`。旧 v2 及既有 v3、原有 BYOK 和本机账本不需要修改配置。Rust 调用方直接构造 `metering::Plan` 时需增加 `limits: None` 或对应对象，旧 JSON 省略此字段仍有效。
4. 通过一笔小额测试对照预留、分项、余额、token 配额和待核对记录，再逐模型放量。回退前停发新增规范，保留兼容其快照的 Portal 服务直到旧任务和 WAL 处理完毕。

#### 价格与证据

| meteringProfile | 计量与上限 |
|---|---|
| `jev-input-v1`、`clairic-input-v1` | 分别绑定 `typesafe-systemone`、`cloudflare-clairic`。将 10.6 的请求约束放在 `limits.decision`，可用 `limits.served_model` 锁定实际版本。整单只记一对 `usage.input.tokens`、`usage.output.tokens`。输出单价和保底为零、步长为一，配额包含输出 |
| `speech-tokens-ws-v1` | DashScope ASR/TTS 的原生 WS 或使用该上游的语音桥。按同一对输入、输出 token 独立报价，`limits.max_units` 限制音频秒数或字符数。只接受输入结束后的 `task-finished`，其中 `input_tokens + output_tokens = total_tokens`。原时长和字符合同继续独立使用 |
| `video-total-v1` | 终态输入时长 I、输出时长 O 以毫秒记录，核对供应商计费时长 D = I + O，只收 `video.billable.duration` |
| `video-reference-v1` | 有参考视频时 D = max(I, O) + O，否则 D = O。要求请求、终态 `has_reference` 和时长相符，可按 `mode=reference/standard` 定价 |
| `video-mixed-v1` | 分别收 `video.input.duration`、`video.output.duration` 和 `image.input.count`，图片数需与提交证据一致 |
| `video-tokens-v1` | 只对 `video.output.tokens` 收费。使用供应商已计费的 `completion_tokens`，有 `total_tokens` 时必须相等。保底为零、步长为一，明细原始用量留空，配额核销计费 token |

示例为 Jev 单次合同。输入 120、输出 12 时，按每百万输入 0.05 USD 收取 0.000006 USD，配额扣 132。以下为示例价，单位金额与数量均用十进制字符串。

```json
{
  "unit": "multi_meter",
  "meteringProfile": "jev-input-v1",
  "meteredPlan": {
    "schema": 3,
    "currency": "USD",
    "limits": {
      "served_model": "jev-v1",
      "decision": {"max_request_bytes":4096,"max_items":3,"max_state_question_bytes":512}
    },
    "components": [
      {"id":"input","meter":"usage.input.tokens","unit":"token","scope":"request","maxAssets":1,"minimum":"0","quantum":"1","maximum":"1024","rates":[{"when":{},"amount":"0.05","per":"1000000"}]},
      {"id":"output","meter":"usage.output.tokens","unit":"token","scope":"request","maxAssets":1,"minimum":"0","quantum":"1","maximum":"64","rates":[{"when":{},"amount":"0","per":"1000000"}]}
    ]
  }
}
```

视频沿用 10.6 的兼容上游字段约定，每个任务一个成片。设置整秒的 `limits.max_output_ms`，参考视频设置 `max_input_ms`，混合输入设置 `max_images`。按需设置 `served_model`。OpenAI 兼容协议从终态 `usage` 采集，核对 `seconds/size`。Veo 从 `response.usage` 采集，核对实际 MP4 时长、分辨率和音轨。扩展字段依赖具体上游，不保证所有同协议模型都会提供。

#### 只结算一次

- 网关核对授信中的模型、价格版本、规范、上限、分项预算、金额及 token 总量。普通请求沿原 WAL 重投相同事件。Portal 按授信快照复算，核对分项和金额，在同一事务入账。独立重发普通 HTTP 请求会产生新的上游调用。
- 视频必须带稳定的 `Idempotency-Key`。`tasks/prepare` 原子创建 UNKNOWN 和任务，固定输出时长、画面规格、参考和图片数。网关仅绑定资源，不从建单响应或客户端查询扣费。Portal 使用持有有效租约及版本号的轮询结果，按原快照核销一次。缺少证据的终态保留冻结并转 `NEEDS_REVIEW`。相同键重试复用原任务，内容冲突或无法确认是否已提交时阻止再次生成。
- OpenAI Chat 允许普通内容帧的 `usage: null`。最终必须有完整输入输出计数、结束原因和 `[DONE]`。相同终值重放不累加。错误类型、重复键、总分矛盾、终值改写或截断均不能结算。
- Messages 的 `message_start.message.usage` 与 `message_delta.usage` 是累计快照。缺项沿用上次计数，显式零按零处理。非缓存输入、缓存读、缓存写及输出各自不允许倒退。首帧输入 4、缓存读 1、输出 1，尾帧输入 6、输出 5，最终输入 7、输出 5。尾帧只给输出 7 时，最终输入 5、输出 7。必须取得含输出终值的结束帧以及 `message_stop`。
- 已发送的请求在可信终态前断流、超限或证据冲突，按 `UNKNOWN` 保留预留，实收为空。进度与心跳均不单独扣款。已有可信终态时，后续对客户端的投递失败不再触发第二次扣款。

回归入口为网关的 `stream_evidence`、`governance::portal` 和 Portal 的 `video-evidence.test`、`metered-adapters.integration`、`metered-online.integration`。联调使用真实网关、Nest 和独立迁移的 PostgreSQL，供应商由本地测试服务模拟。


### 10.8 UNKNOWN 自动对账与解冻

当网关无法确认费用时，保留原始 `UNKNOWN` 和冻结额。后续对账只追加一次裁决。一个请求只由签发预留的账本核销。运营人员不得把同一批回执同时导入两个账本。

| 新证据 | 账户动作 |
| --- | --- |
| 完整、可关联的最终用量 | 按原销售合同重算。一次扣除实收，释放整笔预留，剩余可用额度增加预留与实收之差 |
| 逐请求确认 `NO_CHARGE` 或 `UNSENT`，没有与之矛盾的已用数量 | 零扣款，释放原预留和占用的 token。已执行免收和未执行分开留痕 |
| 空白回执、供应商成本为零、日汇总、HTTP 错误、断流或超时 | 继续冻结。不得按进度补扣、按预留上限收款，或按等待时长退款 |
| 证据冲突、用量回退、超出上限、客户价超过冻结额 | 保留冻结，检查原请求和供应商凭证。已结清账单不能再次扣款 |

例：Messages 首帧普通输入 4、缓存读取 1、输出 1，随后断流。若独立终态回执为总输入 7（含缓存读取 1）、输出 5，按普通输入 6、缓存读取 1、输出 5 分项收费，配额合计 12。首帧不再相加。若回执只有 1 个输入，或输出超过请求指定的 10 个 token，保留冻结。正常终态已结算的请求即使收到重复回执也不创建新分录。

#### Portal

1. 先升级 Portal，按常规流程部署迁移 `20261223000200_task_review` 和 `20261224000100_supplier_request_lookup`，再升级网关。保留旧授权和 WAL。迁移为在途任务增加复核期限，不补发任务、不移动余额。
2. 在网关 `[portal.supplier_routes]` 绑定实际上游 URL 和来源 ID。在 Portal 配置 `SUPPLIER_RECONCILIATION`，先核验连接器保存的 `X-Client-Request-Id`，再按来源显式开启 `autoResolve`。未开启的来源只核对。无法回传该 ID 的链路保持人工核对。协议细节见同级仓库 `docs/gateway-billing.md`。
3. 只采信达到完整水位的逐请求凭证。旧 token 回执仍有效，可给出额外的互斥 TTL 档。媒体旧价使用 `units` 和 `tier`。v3 使用完整 `measurements`，文本支持旧四计数转换。核销重用原授信的费率、分项预算、任务快照和额度。绑定了来源的 v3 文本请求在未决事件里记录已知下限和 `progress:cap=N`，缺失数量保留 null。
4. 原始用量、供应商证据都不改写。自动核销、人工裁决和任务轮询争用同一账户锁和唯一裁决记录。余额、额度、授权、明细、审计和 outbox 在同一事务提交。回执先于网关 WAL 到达时保持 `WAITING` 并重试，确定性冲突进入 `REVIEW`。
5. `GATEWAY_TASK_TIMEOUT_MS` 默认 24 小时，范围 30 秒到 30 天。未绑定超时进入 `BIND_TIMEOUT`，轮询超时进入 `POLL_TIMEOUT`。后台终止旧租约，任务进入 `NEEDS_REVIEW`，冻结额不变。迟到的合法绑定可恢复轮询。已绑定任务的最终回执必须带同一个 `taskResource`。重试只查原任务，已完成的裁决不能重新开启。

#### 本机独占账本

本机自动核销默认关闭。在已有 `[access.accounting]` 中加入一项，保留原日志路径和账户配置。

```toml
reconciliation_file = "/var/lib/restai/audit/receipts.json"
```

这是受信任的财务输入。仅允许运营侧核验供应商凭证的进程写入，网关只读，目录不可由推理用户写入。先写临时文件再在同一文件系统原子替换。写入方按网关发给上游的 `X-Client-Request-Id` 关联在本机日志中已落盘的请求，再带回原授权、账户、公开模型、币种和价格版本。事件 ID 为 boot 的 32 位小写十六进制文本、冒号和十进制序号。示例如下。

```json
[
  {
    "event_id": "01010101010101010101010101010101:7",
    "receipt_id": "provider-a-request-7",
    "grant_id": 3,
    "account_id": 1,
    "model": "text",
    "currency": "USD",
    "price_version": 1,
    "result": {"outcome": "FINAL", "input": 7, "output": 5, "cached": 1, "created": 0, "total": 12}
  }
]
```

- 适用于启用后具备请求关联和输出上限的本机 token 请求。输入包含互斥的缓存读取和写入量，`total = input + output`。严格分项合同所需的上游明细通过 `result.details` 提供，仍须通过原合同校验。免收或未执行只发送 `{"outcome":"NO_CHARGE"}` 或 `{"outcome":"UNSENT"}`，不能携带用量或金额。
- 有待核对记录时，写入线程每秒最多读取一次普通文件，每页最多 128 笔、1 MiB。文件损坏、同页重复事件或重复凭证时不处理整页。身份、原版本或用量不符时该笔保持未决。凭证号须在本账本内唯一。只在看到日志中对应的 `Resolution` 后移出文件，未落盘的请求可在下一轮匹配。
- 先用原始快照核价，再向日志追加裁决。重启时重算并验证金额和明细。退款计入原授信的已退部分，按原归属日和月更新余额索引。当前周期有可重新分配的 Token 时，本机通过已有的 `Return` 和 `Grant` 归还空余额度并重新授信，无需重启。在途请求仍归原授信，完成后只释放未用部分。回退版本须能读取原日志中的 `Resolution` 等事件。
- 本机和 PostgreSQL 的 `AccountingStatus.unknown` 统计已落账且尚未核销的非视频记录，包括没有自动对账关联的旧记录。重启时从账本恢复，PostgreSQL 节点以最近同步的事件为准。旧版未绑定的 UNKNOWN、没有落盘请求的崩溃敞口、缺少所需明细的会话都不自动解冻。语音和视频沿用专用证据路径，视频未决数量看 `video_unsettled`。

### 10.9 按请求预留、批量授信与流式增额

本机、PostgreSQL 直连和 Portal 均支持收紧纯文本输入上限。批量授信与流式增额仅用于 Portal。默认保留原来的预留方式。部署时先为 Portal 应用 `20261224000200_stream_credit` 迁移并升级服务端，再升级网关。以下各项独立启用，示例值不代表任何具体供应商的保证。

```toml
# 加入现有 [portal] 段
v3_grant_batch = 3
request_output_bound = true

# 键为实际的上游模型名。两种保证只可选其一。
[token_counting.verified_input_margin]
"model-with-matching-tokenizer" = 12

[token_counting.verified_byte_overhead]
"model-with-provider-byte-limit" = 32

# 仅为实现下述暂停协议的上游配置，键为完整流式 URL
[portal.stream_windows."https://inference.example/v1/chat/completions"]
step = 256
ack_url = "https://inference.example/credit"
```

#### 输入和输出

- 完成请求改写后，按最终上游模型选择本地 tokenizer 和聊天模板。启用 `local-tokenizers` 并为对应模型配置 `[[token_counting.tokenizers]]` 后，可使用已验证的分词结果加固定余量。仅当供应商明确保证输入不超过最终 JSON 字节数加固定开销时，才能使用 `verified_byte_overhead`。同名上游模型的所有部署必须满足相同保证。
- 仅为 OpenAI Chat、Anthropic Messages 的简单纯文本消息收紧输入。工具、媒体、隐式状态、无法识别的字段或分词失败沿用原模型上限。输入合计包含未缓存输入、缓存读和缓存写。超出预留的上游用量不能作为终态入账。
- v2 按原价目中最贵的适用输入与输出费率预留。Portal v3 的 `text-tokens-v1` 可开启 `request_output_bound` 单独使用已校验的输出上限。每个分项分别考虑最低计量、进位、最大值、资产数和最高费率。原有价目、分项预算和终态计价逻辑保持不变。输入和本次已授权输出还要分别校验总量。
- 本机将收紧后的输入上限写入结算日志。Portal 用 `text_reservation` 固定模型、价格版本、输入上限、总输出上限及可选步长。核销与重放均使用原快照。未配置时，原有日志和 v2 余额块仍可继续使用。

#### 一次申请多笔独立授信

`v3_grant_batch` 取 1 至 16，默认 1。网关同一批发送主请求 UUID 和额外的 `prefetch_ids`。Portal 在账户事务中按余额、消费限额、Key 预算、Token 额度及批次限额缩小批次，每笔独立冻结。重试沿用原有 ID 列表。只够一笔时仍可放行一笔。

网关只领取账户、Key、模型、价格版本、计量规范和预留条件一致的授权，同一份授权只允许一个请求领取。空闲约 5 秒或授权到期后，存活节点按现有 WAL 归还未领取的额度。峰值并发能减少授信往返，低频模型或输入差异较大时宜保留单笔申请。BYOK、委托、异步视频任务和分段增额均不进入预取池。宕机后仍需有证据才能归还，过期不自动解冻。

#### 可暂停的流式上游

1. 普通 SSE 预留完整输出上限。若上游保证能在每个额度边界暂停，网关可只冻结输入和第一段输出，用 `X-RestAI-Credit-Id` 发送随机关联值，`X-RestAI-Output-Limit` 发送当前累计输出上限。上限包含供应商可计费的全部输出，不能只限制已发送给客户端的可见文本。
2. 上游若需继续，在达到上限时暂停，发送内部 SSE 事件 `event: restai.credit`，`data` 为当前累计上限的十进制整数。网关拦截该事件，向 Portal 的 `POST /api/billing/gateway/grants/advance` 提交原授权、原事件、from 与 to。每次最多前进一个 step，最后一段截断至请求上限，最多 128 段。
3. Portal 在事务中核对余额和限额，按两个累计上界之差追加冻结。网关核对结果后向同源的 `ack_url` 发送 `{"credit_id":"…","output_limit":512}`，上游须返回 HTTP 204。上游不得自行增加额度，也不得把重复确认相加。确认接口不携带 Portal 服务令牌或推理密钥。
4. 分段请求强制持久化初始意图和终态。断流、异常用量、追加失败或确认失败均保留 UNKNOWN。若响应丢失或网关崩溃，Portal 在事件匹配后按实际已冻结的累计额度接收旧意图。追加预留不产生实际扣款，只有可信终态或核销事务才产生一次消费。

例如输入上限为 60、请求输出最多 10、步长为 4，首次冻结 64 个 Token，增额一次后累计 68 个 Token。若终态输入 10、输出 6，扣 16 个 Token，再归还 52 个 Token。若上游未能确认增额，保留 68 个 Token 待核对。

停用时先停止新预取和分段请求，排空在途调用与 WAL，保留能处理新快照的结算服务，直至所有未决授权完成核销。

### 10.10 账本后端与多实例共享余额

`billing_backend` 可显式选择 `local`、`postgres` 或 `portal`。省略时按原有配置选择。不同后端互斥，网关不自动切换扣款来源。数据库模式独立于 Portal HTTP 服务，使用本地鉴权和价目，将既有授信、结算、视频状态及核销事件写入 PostgreSQL。各实例只从已提交的授信中预留，共享同一账本的账户余额和日月限额。

数据库按账本加锁，提交时同时写入事件、唯一回执和账户余额。节点保留已同步到磁盘的待提交批次，重启后核对数据库回执，防止提交成功但确认丢失时重复消费。具体配置、迁移边界、充值与回归步骤见[直连账本说明](postgres-ledger.md)。

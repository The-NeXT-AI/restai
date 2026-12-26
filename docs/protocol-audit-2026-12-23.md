# RestAI 协议兼容性审计

> 以下保留修复前的复现结果。当前行为、迁移示例和回归验证见[协议修复对照表](protocol-compatibility.md)。

2026-12-23 · 工作树基线 `e4b658016f5acae0078ccb8619880b5c6b83421e` · [资料索引与校验值](protocol-audit-2026-12-23.sources.json)

## 先处理哪些问题

| 优先级 | 触发条件与影响 | 建议的验收条件 |
| --- | --- | --- |
| P0 | 使用仓库根配置时，两条路由都选择了已退役的 Claude Sonnet 4.5。[退役表][a-deprecations] | 替换示例与路由指向，分别用 Chat 和 Messages 测试普通文本、流式和工具调用。 |
| P0，启用该桥接时 | Gemini Live 的正常回合结束事件带 `interactionStatus`，转换器会拒绝。严格计量还可能过早结束。[Live 事件][g-live] | `IN_PROGRESS` 后仍可接收输出，`IDLE` 后才结束，累计用量只结算一次。 |
| P1 | GPT Image 跨协议转换会拒绝官方默认请求，反向会附加官方不支持的参数。[图片生成][openai-images] | 两个方向都用省略 `response_format` 的 GPT Image 样例测试。 |
| P1 | Responses 转换丢参数、虚报工具配置、生成的事件缺字段。Gemini Interactions 合成结果缺必填时间。[Responses][oa-resp-obj]、[Interactions][interactions] | 固定官方类型和 OpenAPI 验证 JSON、SSE 与错误路径，对照原请求的工具与限制。 |
| P1，有迁移期限 | OpenAI Speech 的模型将在 **2027-01-06** 关停，距离本次检查 14 天。多套旧媒体接口已经下线。[Speech][openai-speech]、[停用日历][oa-deprecations] | 对仍使用官方直连的路由先迁移，再用旧协议兼容测试防止误删第三方能力。 |

优先级按使用对应路由时的影响评估。P0 表示正常调用可能直接中断，P1 表示语义、互操作性、计量风险或临近下线，P2 表示能力缺口或产品范围。没有线上流量统计，无法推断受影响用户数。

## 检查范围与证据

- 以 [运行时注册](../src/gateway_runtime/src/extensions/plugin.rs#L274)、[对话](../src/kernel/src/protocol/builtin.rs)、[实时](../src/kernel/src/protocol/realtime/mod.rs#L13)、[操作表](../src/kernel/src/protocol/operations/mod.rs#L212) 和实际枚举结果为界。共 **42 个适配器**，包括 5 个对话、4 个实时、33 个资源及媒体等操作，后者包含 2 个语音 WebSocket。索引的 `adapters` 逐个关联资料，`related` 收录模型列表、计数、兼容服务、MCP、传输和可观测性规范。
- 从官方站点和官方 SDK 仓库下载 **159 份**公开资料，记录每次获取的 UTC 时间、原始地址、重定向、字节数与 SHA-256。部分 SDK 文件来自滚动分支，以归档内容为准。对重要字段同时看参考页和 SDK 类型。旧接口保留的参考页不能证明仍在服务。
- **原生**指同一协议下的转发，很多请求、响应和流事件可直接通过，但认证、头部、资源归属和计量仍可能介入。**转换**指经 RestAI 中间表示重编码。下文标有转换的问题不能直接推及原生路径。[操作转发](../src/gateway_runtime/src/gateway/engine/operations.rs#L252)、[响应处理](../src/gateway_runtime/src/gateway/engine/operations.rs#L636)、[头策略](../src/gateway_runtime/src/gateway/engine/http_policy.rs#L32)
- **复现**编号对应归档 `results.txt` 中的本地 Rust 探针。其他判断来自文档与代码对照或已有测试。没有用真实密钥调用供应商，没有检查部署配置、账单或所有模型特例。公共协议以仓库实际接入面为限，第三方自定义插件、私有 Portal 与联邦接口没有外部官方标准可比。
- [Portal 清单](../src/gateway_runtime/src/config/catalog_protocols.rs#L2) 只列 26 种上游、25 种客户端。例如 `gemini` 在上游列表中，客户端列表没有它。Clairic、SystemOne、S3 上传、部分资源操作也不在清单内。静态注册数不能当作 Portal 可配置数。

### 适配器速查

| 注册范围 | 协议名 | 主要差异或限制 |
| --- | --- | --- |
| 对话 5 | `openai`、`openai-responses`、`anthropic`、`gemini`、`gemini-interactions` | 版本、工具配置、推理参数、流式事件和安全拦截，见第二节。 |
| 实时 4 | `openai-realtime`、`openai-responses-ws`、`openai-live`、`gemini-live` | 回合终态、多路复用和错误恢复，见第三节。 |
| 资源 7 | `openai-response-get`、`openai-response-delete`、`openai-response-cancel`、`openai-response-input-items`、`gemini-interaction-get`、`gemini-interaction-delete`、`gemini-interaction-cancel` | 核对权限与状态，Gemini 的 GET 断线续传参数被拒绝。 |
| 图片 4 | `openai-images`、`openai-image-edits`、`gemini-images`、`imagen-images` | GPT Image 参数不一致、编辑转换受限，Imagen 已关闭。 |
| 音频 6 | `openai-speech`、`gemini-speech`、`openai-transcriptions`、`openai-translations`、`dashscope-asr-ws`、`dashscope-tts-ws` | 旧端点迁移、参数丢失、取消和用量快照。 |
| 视频 8 | `openai-videos`、`openai-video-get`、`openai-video-delete`、`openai-video-list`、`openai-video-content`、`openai-video-remix`、`veo-videos`、`veo-video-get` | 官方旧服务关闭，兼容端点与模拟测试可独立保留。 |
| 检索 5 | `openai-embeddings`、`cohere-embeddings`、`dashscope-embeddings`、`cohere-rerank`、`dashscope-rerank` | 输入用途、批量支持和计量字段。 |
| 专用 3 | `typesafe-systemone`、`cloudflare-clairic`、`s3-audio-upload` | Clairic 项数限制过严，其余两个限已审查的原生或存储路径。 |

## 一、模型和接口生命周期

| 状态 | 涉及位置 | 对齐建议 |
| --- | --- | --- |
| 已退役 | [根配置](../restai.toml#L48) 的 `/v1/chat/completions` 和 `/v1/messages` 共用 Anthropic 官方地址。移除供应商前缀后是 `claude-sonnet-4-5`。带日期和无日期 ID 都已在 2026-11-30 退役。[Anthropic 退役表][a-deprecations] | 按官方当前表优先验证 `claude-sonnet-5-6`，同步处理下节中的参数限制。该日期适用于这里配置的 Anthropic 直连。 |
| 已关闭 | `openai-videos`、`openai-video-get`、`openai-video-list`、`openai-video-delete`、`openai-video-content`、`openai-video-remix` 对应的 Sora 2 与 Videos API 已于 2026-09-24 关闭。[官方历史参考][openai-videos] | 标记为历史兼容，官方没有一对一替代。保留 mock 和兼容供应商的测试价值。[本地多模态样例](../src/core/examples/multimodal.toml#L1) 明确只指向模拟服务。 |
| 已关闭 | `imagen-images` 对应的 [Imagen][imagen] 已在 Gemini API 关闭。`veo-videos`、`veo-video-get` 所用的 [Veo 3.1 Preview][g-video] 在 Gemini API 于 2026-10-22 关闭。 | 图片优先验证 `gemini-images` 的 [GenerateContent][g-image-gc]。视频需按 [Omni Flash / Interactions][g-omni] 重新验证任务、文件及用量，不能复用 Veo 的状态和计费假设。结论不外推到 Vertex AI。 |
| 即将关闭 | `openai-speech` 的 [Speech 模型][openai-speech] 至 2027-01-06。`openai-translations` 的 [文件翻译端点][oa-translations] 至 2027-02-26。 | 分别评估 [Realtime 语音][oa-saying] 与 [Realtime 翻译][oa-translating] 的会话、分帧、结束和音频编码。仅更改模型名不足以迁移。`openai-transcriptions` 的 [文件转写][oa-transcriptions] 仍有可用模型，单独核查所选模型的退役时间。 |
| 示例风险 | [OpenAI 示例](../src/core/examples/openai.toml#L9) 的 `gpt-4.1` 计划于 2027-01-14 关闭。[Live](../src/core/examples/openai-live.toml#L9) 和 [WebRTC](../src/core/examples/openai-live-webrtc.toml#L4) 的 `gpt-live-1` 计划于 2027-06-01 关闭。[OpenAI 日历][oa-deprecations]、[Live 模型页][oa-live-model] | 更新示例并跑一次 API 形状测试。Live 官方推荐 `gpt-live-1.1`。 |
| 已自动改道 | [Gemini 示例](../src/core/examples/gemini.toml#L7) 的 `gemini-2.5-flash` 自 2026-12-01 起自动路由到 `gemini-3.5-flash-lite`。[Google 模型变更][g-deprecations] | 仍可能成功调用。检查显式定价、计量规则和能力标签是否仍匹配。 |

## 二、对话、推理与流式输出

### Anthropic Messages

1. **P1 · 模型与 API 版本要分开迁移。** [适配器](../src/kernel/src/protocol/anthropic/mod.rs#L54) 默认写 `anthropic-version: 2023-06-01`，[现有测试](../src/embed/tests/conformance.rs#L49) 固定了这一选择。[官方仍列出旧版本][a-version]，此次没有发现它已停用的公告。新 SDK 对应的 [2026-10-21 迁移规则][a-change] 涉及采样参数、消息内容与引用校验，当前未见按版本切换的完整校验。即使原生转发正文，也要检查出站版本和 beta 头。建议对 Messages 和 count_tokens 分别覆盖两个版本。
2. **P1 · A3。** 转成 `claude-sonnet-5-6` 的请求仍带 `temperature=0.4` 和 `top_p=0.9`。[请求编码](../src/kernel/src/protocol/anthropic/request.rs#L304) 还会把强制选工具转换为 `any`。按 [Sonnet 5.6 迁移说明][a-56] 检查采样、禁用思考、显式预算、强制工具与 assistant 预填。模型不接受的参数应在出站前提示或按明确策略转换。新 API 版本还会跨模型拒绝 `temperature`、`top_p`、`top_k`。
3. **P1 · A1。** [响应解码](../src/kernel/src/protocol/anthropic/response.rs#L55) 将 `pause_turn` 变成长度上限，客户端无法辨认可续跑的服务端工具回合。`schema_enforcement_failed` 被当成未知停止原因。按 [官方停止原因][a-stop]，后者必须丢弃结果，不能执行工具。保留当前拒绝的保护，补专用错误，并测试流中已经到达的工具片段。
4. **P2 · A2。** 转换器拒绝文本块 `citations`，流式 `citations_delta` 没有对应映射。[流解码](../src/kernel/src/protocol/anthropic/stream.rs#L207)、[引用协议][a-citations]。`thinking.display=titles`、[可恢复 Messages beta][a-resume] 等新功能也需配套版本头、状态和事件支持，在完成前宜走受控原生路由。[推理参数](../src/kernel/src/protocol/reasoning.rs#L80)、[更新说明][a-updates]

### OpenAI Chat Completions 和 Responses

| 级别与复现 | 观察到的转换行为 | 官方约束、影响和建议 |
| --- | --- | --- |
| P1 · A4 | `openai-responses → anthropic` 输入 `reasoning={effort: high, summary: auto}`，结果只剩 `output_config.effort=high`。[推理编码](../src/kernel/src/protocol/reasoning.rs#L229) | [Responses 的摘要请求][responses-create] 与推理强度是两项控制。当前与[禁止转发不支持语义的测试](../src/embed/tests/conformance.rs#L163)冲突。优先在转发前明确拒绝，或在实现可验证的摘要映射后同步修改测试。 |
| P1 · R1、R5 | 请求带一个工具、`tool_choice=none`、`parallel_tool_calls=false`。请求转换保留了它们，合成响应却固定为 `[]`、`auto`、`true`。[响应构造](../src/kernel/src/protocol/responses/response.rs#L202) | [官方 Response 类型][oa-resp-obj] 表达本次响应的工具配置。需要让合成响应拿到实际请求上下文。缺少明细时，当前 `usage` 还会省略 [SDK 必填的两个 details 对象][oa-resp-usage]。应区分未知值与真实零值。 |
| P1 · R2 | 合成的 `response.created`、`response.in_progress` 的嵌套响应缺上述三项工具字段。`response.output_text.delta` 与 `.done` 都缺 `logprobs`。[流编码](../src/kernel/src/protocol/responses/stream.rs#L692) | [事件参考][openai-responses] 及官方 SDK 的 [Delta][oa-text-delta]、[Done][oa-text-done] 类型将其声明为数组。未请求概率时应按官方样例输出空数组，补严格类型校验。 |
| P1 · O2 | Chat 请求上限为 1，转 Responses 时 [编码器](../src/kernel/src/protocol/responses/request.rs#L242) 直接提升为 16。 | 目标接口的最小值和调用方上限冲突时应拒绝或显式要求选择降级，避免突破原上限。[创建响应][responses-create] |
| P2 · R3、R4 | `max_output_tokens` 可解码，`max_messages`、`steered`、`reasoning_deadline_exceeded` 被拒绝。`stream_options` 也被拒绝。[解码](../src/kernel/src/protocol/responses/response.rs#L42)、[流式分支](../src/kernel/src/protocol/responses/stream.rs#L860) | 补 [未完成原因][oa-resp-obj] 与 [流选项][responses-create] 的枚举、未知值策略和事件测试。避免把暂停、转向和额度耗尽混为同一结束原因。 |
| P2 · O1、O3 | Chat 的 `metadata` 通过类型检查，转无状态 Responses 后消失。`safety_identifier` 会被明确拒绝。[Chat 请求](../src/kernel/src/protocol/openai/request.rs#L12)、[公共字段处理](../src/kernel/src/protocol/request_support.rs#L209) | [Chat 参考][openai-chat] 中的追踪、安全标识及多候选、音频、概率等能力不能由现有转换全部表达。区分必须保留、明确拒绝与显式允许舍弃三种策略。 |

资源层已有 `openai-response-get`、`openai-response-delete`、`openai-response-cancel`、`openai-response-input-items`，也有 [输入计数][oa-count]。未发现独立的 [`POST /v1/responses/compact`][oa-compact] 适配器。路由选项、共享密钥的资源归属和严格计量会进一步限制状态操作。[操作列表](../src/kernel/src/protocol/operations/mod.rs#L212)、[压缩指南][oa-compaction-guide]

### Google GenerateContent 和 Interactions

`gemini` 使用 GenerateContent，`gemini-interactions` 使用单独的 Interaction 资源与事件格式。

- **P1 · G1、G5。** [Interactions OpenAPI][interactions] 的 `Interaction.required` 包含 `status`、`created`、`id`、`steps`、`updated`。[合成 JSON](../src/kernel/src/protocol/interactions/response.rs#L253) 的注释将时间戳称为可选，实际缺少 `created`、`updated`。即使中间结果已知缓存输入为 3、推理输出为 1，输出也只保留输入、输出与总量。把网关创建和更新时间传给编码器，使用规范的 ISO 时间并保留有依据的明细。该发现针对完整资源，不能据此要求每个增量都带时间。
- **P1 · G2。** `gemini-interaction-get`、`gemini-interaction-delete`、`gemini-interaction-cancel` 均已注册。官方 GET 允许 `stream` 和 `last_event_id`，但 [查询校验](../src/kernel/src/protocol/operations/mod.rs#L476) 拒绝 `stream=true&last_event_id=e1`。另有 [JSON 状态](../src/kernel/src/protocol/interactions/mod.rs#L112) 和 [终态事件](../src/kernel/src/protocol/interactions/stream.rs#L332) 对 `requires_continuation`、`continuation_token` 支持不足。应把资源重连、任务续跑和普通 SSE 去重分别测试，维持资源归属校验。[Interactions 参考][g-interactions]
- **P1 · G4。** [GenerateContent][gemini] 允许提示被拦截时只给 `promptFeedback.blockReason`，没有候选。输入 `SAFETY` 后 [JSON 解码器](../src/kernel/src/protocol/gemini/response.rs#L17) 报缺少 `candidates`。建议在读取候选前先解析拦截原因，流式路径做同等测试，保留安全终态，避免被当成上游故障重试。[流处理](../src/kernel/src/protocol/gemini/stream.rs#L216)
- **P2 · G3、G6。** [Helium][g-thinking-x] 支持 `XHIGH`。[思考等级](../src/kernel/src/protocol/reasoning.rs#L145) 接受 `HIGH`，拒绝 `XHIGH`，跨协议映射也止于 HIGH。`safetySettings` 会被明确拒绝。安全配置、`cachedContent`、模型特有工具和 [thought signatures][g-sig-gc] 应优先保留原生语义，无法表达时明确拒绝，避免静默移除安全控制。

### 错误、计数、模型列表与兼容厂商

- **P2 · 网关自建错误。** [Anthropic](../src/kernel/src/protocol/anthropic/mod.rs#L68) 对不同状态统一输出 `api_error`，[Gemini](../src/kernel/src/protocol/gemini/mod.rs#L111) 统一输出 `GATEWAY_ERROR`。与 [Anthropic 分类][a-errors]、[Google 状态][g-errors] 不完全一致。建议按 HTTP 状态和错误来源映射类型，继续脱敏，并为参数错误、限流和服务过载分别测试客户端重试。
- [计数实现](../src/kernel/src/protocol/counting.rs#L30) 已包括 [Messages count_tokens][a-count]、[Responses input_tokens][oa-count] 和 [Gemini countTokens][g-count]。RestAI 的 Chat、Interactions 计数入口属于网关扩展。[/v1/models](../src/gateway_runtime/src/gateway/engine/catalog.rs#L162) 提供网关可见模型目录，不能据此推断 [OpenAI][oa-models]、[Claude][a-models]、[Gemini][g-models] 的全部列表、过滤、分页和详情语义均已提供。
- [四家兼容服务测试](../src/embed/tests/reasoning.rs#L27) 验证了自定义字段在原生 Chat 链路的保留。不同厂商的 [DeepSeek 推理][deepseek]、[Kimi 历史保留][kimi]、[GLM 思考][glm]、[MiniMax 调用][minimax]、[通义千问深度思考][ds-reasoning] 及 [OpenRouter reasoning][or-reasoning] 有独立规则。`reasoning_content`、`reasoning_details`、`thinking.keep`、`clear_thinking`、`enable_thinking` 等不能视为通用 OpenAI 字段。[跨协议转换](../src/kernel/src/protocol/reasoning.rs#L229) 对部分历史保留控制主动拒绝。建议按供应商、模型、协议维护能力表，分别验证多轮工具回放和流式用量。兼容字段能往返并不证明特定在售模型接受它们。

## 三、实时会话及 WebSocket

### P0 · Gemini Live 正常终态被拒绝

[Live 事件定义][g-live] 规定 `serverContent.turnComplete` 同时带 `interactionStatus`。`IN_PROGRESS` 仍可能有后续输出，`IDLE` 表示处理完成。L1 在 `openai-realtime` 客户端与 `gemini-live` 上游之间发送相同的结束事件，只改变状态字段。

| 输入中的 `interactionStatus` | 当前 Gemini Live → OpenAI 转换结果 |
| --- | --- |
| `"IN_PROGRESS"` | 拒绝该字段 |
| `"IDLE"` | 拒绝该字段 |
| 省略，对照组 | 产生 `response.done` |

[Gemini 解码](../src/kernel/src/protocol/realtime/conversion/gemini.rs#L182) 没有把状态加入允许列表，反向 [OpenAI 事件转换](../src/kernel/src/protocol/realtime/conversion/openai.rs#L278) 只合成 `turnComplete`。[严格计量](../src/gateway_runtime/src/gateway/engine/websocket/meter.rs#L534) 也仅凭该布尔值识别终态。若过早锁定已到达的用量，后续更新可能被当成冲突。这里确认了状态判断风险，尚无真实扣费错误的证据。

建议用同一组事件驱动转换与计量，覆盖 `IN_PROGRESS → 再次输出 → IDLE`、中断、用量先到或后到、重复事件以及旧节点省略状态的情况。现有手动回合桥接仍需区分 [Live 原生功能][g-live-guide] 中的自动语音活动检测、视频、GoAway 和会话恢复。新 [Live Interactions][g-livex] 也需要单独确认握手与状态，当前没有独立注册项。

### P1 · OpenAI 可恢复错误导致整条连接关闭

[Realtime 服务端事件][oa-rtserver] 明确多数错误后会话可继续。[Responses WebSocket][oa-websocket-mode-guide] 支持按 `stream_id` 并行处理多个会话。[计量器](../src/gateway_runtime/src/gateway/engine/websocket/meter.rs#L440) 在判断是否严格计量前，遇到 `type=error` 或含 `error` 的事件就返回失败。[连接循环](../src/gateway_runtime/src/gateway/engine/websocket/mod.rs#L560) 会在转发前退出并走[关闭逻辑](../src/gateway_runtime/src/gateway/engine/websocket/mod.rs#L616)。该路径同时影响普通原生转发，某个请求失败可能中断其他流。

建议区分连接错误、可恢复事件错误和单个流失败。先用两条并发流加一个错误帧验证其他流能完成，再决定严格计量支持范围。当前 [严格模式](../src/gateway_runtime/src/gateway/engine/websocket/meter.rs#L309) 拒绝 `stream_id`，共享租户限制 `previous_response_id` 的归属。这些是明确的产品边界，不应在尚无分流计量或授权证明时解除。

### P2 · Live、Realtime 和 WebRTC 的入口不同

`openai-live` 有独立 [session.start 处理](../src/gateway_runtime/src/gateway/engine/websocket/live.rs#L30)，不能与 `openai-realtime` 或 `openai-responses-ws` 混用。[现有 WebRTC 入口](../src/gateway_runtime/src/gateway/engine/live_webrtc.rs#L299) 采用受控的一次性 SDP 交换。没有发现完整的 [Live sideband][oa-live-side]、[fork][oa-fork] 和 [Realtime calls][oa-calls] 管理面。若产品需要官方 SDK 直接连接，应单独提供端点、认证、会话归属和计量测试。[Live WebSocket][oa-live-ws]、[Live WebRTC][oa-live-rtc]

## 四、媒体、检索与专用协议

### 图片与语音

| 级别与复现 | 观察到的行为 | 建议 |
| --- | --- | --- |
| P1 · I1、I2 | [图片转换](../src/kernel/src/protocol/operations/convert.rs#L91) 要求 `openai-images` 请求显式指定 `response_format`。[响应转换](../src/kernel/src/protocol/operations/convert.rs#L350) 也有相同限制。反向以 `gpt-image-2.6-flare` 为目标时会强制写入 `response_format=b64_json`。官方 [GPT Image][openai-images] 总是返回 base64，且不支持该参数。 | 以模型族决定默认形状。GPT Image 允许省略且出站不发送该字段，同步修正[示例注释](../src/core/examples/multimodal.toml#L36)。遗留兼容服务单独配置。 |
| P2 | `gemini-images` 与 `openai-images` 的互转限制输出模态、数量、尺寸。`openai-image-edits` 已有原生入口，缺少与 Gemini 编辑语义的通用转换。 | 分别测试 [JSON、multipart 编辑][oa-edits]、[部分图片流][oa-image-generation-guide] 和 [Gemini 图片生成][g-image-generation]。原生 MIME 或 SSE 可以由网关转发，不能将转换限制扩大为全面不支持。 |
| P1 · T1 | [语音转换](../src/kernel/src/protocol/operations/convert.rs#L167) 中，`openai-speech → gemini-speech` 的 PCM 请求带 `speed=1.5`、`instructions=whisper` 和 `stream_format=sse`，结果都没有保留，`alloy` 被直接当作目标音色名。 | [OpenAI 语音][openai-speech] 与 [Gemini 语音][g-speech-gc] 的音色、指令和封装不同。按目标配置音色映射，不可表示的速度、指令或流格式应在转发前拒绝。还应复查 [HTTP 到语音 WS 桥](../src/kernel/src/protocol/operations/speech_ws.rs#L170)。 |
| P1 · D1 | `dashscope-tts-ws` 在 [finish-task 校验](../src/kernel/src/protocol/operations/speech_ws/streaming.rs#L235) 中只允许空输入，拒绝 [CosyVoice 取消指令][ds-tts-client] `payload.input.directive=cancel`。 | 区分正常结束和主动取消，测试取消后的音频、最终事件、用量和重复关闭。 |
| P2 | `dashscope-asr-ws` 实现了任务生命周期和受限音频格式。Paraformer 与 Qwen-Audio 的用量证据不同。[ASR 事件][ds-asr-server]、[Qwen 消息事件][ds-message-server] | 保持单声道、采样率和格式限制的明确提示。Qwen 用量是累计快照，不能逐帧相加。按秒计费不能直接替代按 token 的路由。测试心跳、分句结束、空用量、最终快照以及 [动态上下文][ds-message-client]。 |

### 检索、文档处理与对象存储

- **P1 · C1。** [Cloudflare Clairic][cf] 和 [Clairic Flash][cf-flash] 按图片数加 PDF 渲染页数合计最多 32，每个图片或 PDF 最大 4 MiB，请求体最大 16 MiB。[当前校验](../src/kernel/src/protocol/operations/clairic.rs#L18) 对数组分别限 4。`cloudflare-clairic` 的本地小样本 4 张通过、5 张被拒。建议分开校验总字节数、项数和渲染页数。无法可靠读取 PDF 页数时由上游做最终校验，不能把一个 PDF 当作一页。
- **P2 · E1。** 标准 [OpenAI Embeddings][openai-embeddings] 请求只有模型和输入即可，转 [Cohere Embed v2][cohere-embed] 时 [实现](../src/kernel/src/protocol/operations/convert.rs#L207) 要求调用方提供 `input_type`，且只支持部分浮点表示。`openai-embeddings → cohere-embeddings` 建议从路由显式选择查询或文档用途，避免猜测后导致召回质量下降。
- **P1 · E2。** `dashscope-embeddings` 的 [转换器](../src/kernel/src/protocol/operations/dashscope_retrieval.rs#L24) 生成 [多模态向量接口][ds-mm] 的 `input.contents`，当前只接收单条文本。不能据此宣称已适配 [文本向量批量接口][ds-embed]。应分开选择端点、批量索引和用量格式。[计量解析](../src/kernel/src/protocol/operations/retrieval_usage.rs#L55) 依赖 `input_tokens`，仅有 `total_tokens` 或附加模态明细时需要专门的可信规则。
- **P1 · E3。** `cohere-rerank → dashscope-rerank` 遇到 [百炼重排][ds-rerank] 的 `usage.total_tokens` 样本，排序结果正常，但 [回写](../src/kernel/src/protocol/operations/dashscope_retrieval.rs#L121) 仅读 `input_tokens`，没有生成 [Cohere][cohere-rerank] 用量元数据。相关的优先级、每文档上限和匹配片段语义也需分别核对。不应把总 token 数臆算成搜索计费单位。
- **范围内未发现明确阻断。** `typesafe-systemone` 的 [实现](../src/kernel/src/protocol/operations/typesafe.rs) 与 [System One][ts] 的 JSON、multipart 首个 request 部分、问题和用量主路径相符。文件内容及模型特例仍依赖上游验证。[模型参考][ts-models]
- **产品边界。** `s3-audio-upload` 是网关签发上传凭据及媒体流转的一部分，也可为视频上传服务。已检查 [签名][aws-v4]、[预签名][aws-presign] 及 [分段完成][aws-mpu] 相关路径。[存储实现](../src/gateway_runtime/src/storage/transfer.rs#L171) 考虑了 HTTP 200 内嵌错误。没有验证所有存储供应商、区域和权限组合。

## 五、配套协议抽查

| 范围 | 结论 |
| --- | --- |
| [MCP 2026-07-28][mcp-index] 与 [2025-11-25][mcp-legacy] | [客户端](../src/gateway_runtime/src/extensions/server_tools/mcp.rs#L16) 已识别两个版本，支持发现和远程工具调用。[结果处理](../src/gateway_runtime/src/extensions/server_tools/mod.rs#L394) 只接收文本和结构化输出，[规范允许的图片、音频和资源链接][mcp-tools] 仍受限。属于受控工具子集，扩展时要单独评估授权、大小和内容类型。 |
| [OTLP/HTTP 1.12.0][otel] | **P2。** [导出器](../src/gateway_runtime/src/observability/otel/export.rs#L183) 已区分部分成功和可重试状态码，支持 `Retry-After`。连接失败时采用固定指数间隔，未加入规范要求的随机抖动。建议在现有时限内随机化重试，避免多个实例同时重试。 |
| 传输与观测 | 索引包含 [SSE][sse]、[WebSocket][rfc6455]、[HTTP][rfc9110]、[multipart][rfc7578]、[SOCKS5][rfc1928]、[Trace Context][tracecontext]、[Prometheus][prometheus] 与 [Syslog][rfc5424]。本次以 AI 适配器依赖的路径为主，未做全部 RFC 条款和实现间互操作认证。 |

## 六、复验和证据包

审计期间工作树有并行修改。另用 `git archive e4b658016f5acae0078ccb8619880b5c6b83421e` 导出独立副本复跑，**两次内核探针输出逐字节一致**。文中的代码行以检查时的版本为准，并行改动可能使行号偏移。下表分列两次结果，不能相加当作独立用例数。

| 测试 | 已提交版本 | 检查时工作树 | 归档记录 |
| --- | --- | --- | --- |
| Kernel，全部 feature | 376 通过 | 376 通过 | `base-kernel.log`、`test.log` |
| Gateway Runtime，protocols，lib | 314 通过，8 忽略 | 315 通过，8 忽略 | `base-runtime.log`、`gateway-ok.log` |
| Embed，12 个测试目标 | 108 通过，1 失败 | 108 通过，1 失败 | `base-embed.log`、`embed-all.log` |
| 协议夹具完整性 | 5 份样例，16 条记录 | 同左 | [历史来源清单](../src/kernel/tests/fixtures/protocol-conformance-sources.json) |

[原有校验脚本](../.github/ci/check_protocol_fixtures.py) 检查夹具完整性。2026-10-18 清单的 16 个原始 URL 已全部重新获取，16 个文件的 SHA-256 都有变化。动态页面、导航与渲染也会改变哈希，只有经核实的契约差异才列为问题。原有夹具和引用的历史哈希保持不变。

### 一个失败测试包含两次意外转发

`unsupported_semantics_never_dispatch_upstream` 期望所有输入都在本地返回 4xx，实际在第二项停止。对独立副本创建了额外的观测测试，记录六项输入的实际 HTTP 结果和上游请求次数。原测试和观测测试分开执行。模拟上游恒定返回空对象 `{}`，两次 502 代表网关无法解码这个模拟响应，不能据此判断官方服务返回 502。

| 来源 → 目标 | 输入 | 观察结果 |
| --- | --- | --- |
| Responses → Chat | `previous_response_id` | 400，未发出 |
| Responses → Anthropic | `reasoning.effort=high`、`summary=auto` | 发出 1 次，仅保留 effort，随后 502 |
| Anthropic → Gemini | `thinking.type=enabled`、`budget_tokens=32` | 发出 1 次，转成 `thinkingLevel=LOW`，随后 502 |
| Interactions → Chat | `store=true` | 400，未发出 |
| Interactions → Anthropic | `background=true` | 400，未发出 |
| Gemini → Chat | `safetySettings` | 400，未发出 |

**P1。** [Claude 手动思考预算][a-thinking] 在支持它的模型上至少 1024，较新模型还限制手动预算模式。[当前换算](../src/kernel/src/protocol/reasoning.rs#L324) 将小于 4096 的正预算映射为 low。建议先按来源协议和模型校验预算，并区分数值上限与定性推理强度。摘要控制和预算转换应分别设回归测试，避免首个失败掩盖后续分支。

### 本地复查

仓库中保留报告和 JSON 索引。本次生成的 `target/protocol-audit/protocol-audit-2026-12-23.zip` 还包含 `sources/` 原文、`probes/` 源码与锁文件、`results.txt`、`base-results.txt`、两轮日志以及 `audit_observe.rs` 和 `audit-observe.log`。该目录为构建产物，`cargo clean` 会清除，长期留存请保存归档。原文按索引中的 `file` 定位。解压到同一仓库的 `target/protocol-audit/`，在项目根目录执行以下命令。离线运行需要本机已缓存依赖，集成测试需要本机回环端口。

```sh
python3 .github/ci/check_protocol_fixtures.py
cargo test --locked --offline -p restai-kernel --all-features
cargo test --locked --offline -p restai-gateway-runtime --lib --features protocols
cargo test --locked --offline -p restai-embed --features protocols --no-fail-fast \
  --test conformance --test protocols --test interactions --test count_tokens \
  --test multimodal --test clairic --test typesafe --test live_webrtc \
  --test s3 --test retrieval_usage --test reasoning --test video_billing
cargo run --offline --locked --manifest-path target/protocol-audit/probes/Cargo.toml
```

`audit_observe.rs` 是单独的诊断用例。若需重跑，可在临时项目副本中放到 `src/embed/tests/`，执行 `cargo test --locked --offline -p restai-embed --features protocols --test audit_observe -- --nocapture`。它只记录转发事实，不替代上述断言测试。

## 建议修复顺序

1. 先更新根配置，验证可用模型与头版本，排查仍直连旧媒体接口的部署。在 2027-01-06 前处理 Speech 迁移。
2. 修复 Live 结束状态与错误作用范围。同步修正 GPT Image 参数、摘要丢失、思考预算和语音静默降级。
3. 按官方类型补 Responses 和 Interactions 的 JSON、事件、错误与续跑测试。为每个上游至少增加一组官方合法但当前拒绝的输入，以及一组必须在转发前拒绝的输入。
4. 更新 Clairic、CosyVoice、检索和计量边界，再按实际产品范围扩展受限操作。保留共享密钥的资源隔离、不可验证用量保护和原生透传回归用例。

[a-56]: <https://platform.claude.com/docs/en/models/sonnet-5-6/migration-guide>
[a-change]: <https://platform.claude.com/docs/en/api/migration-2026-10-21>
[a-citations]: <https://platform.claude.com/docs/en/build-with-claude/citations>
[a-count]: <https://platform.claude.com/docs/en/api/messages/count_tokens>
[a-deprecations]: <https://platform.claude.com/docs/en/about-claude/model-deprecations>
[a-errors]: <https://platform.claude.com/docs/en/api/errors>
[a-models]: <https://platform.claude.com/docs/en/api/models/list>
[a-resume]: <https://platform.claude.com/docs/en/build-with-claude/resumption-responses>
[a-stop]: <https://platform.claude.com/docs/en/build-with-claude/handling-stop-reasons>
[a-thinking]: <https://platform.claude.com/docs/en/build-with-claude/extended-thinking>
[a-updates]: <https://platform.claude.com/docs/en/release-notes/overview>
[a-version]: <https://platform.claude.com/docs/en/api/versioning>
[aws-mpu]: <https://docs.aws.amazon.com/AmazonS3/latest/API/API_CompleteMultipartUpload.html>
[aws-presign]: <https://docs.aws.amazon.com/AmazonS3/latest/userguide/using-presigned-url.html>
[aws-v4]: <https://docs.aws.amazon.com/AmazonS3/latest/developerguide/sigv4-query-string-auth.html>
[cf]: <https://developers.cloudflare.com/workers-ai/models/clairic/>
[cf-flash]: <https://developers.cloudflare.com/workers-ai/models/clairic-flash/>
[cohere-embed]: <https://docs.cohere.com/v2/reference/embed>
[cohere-rerank]: <https://docs.cohere.com/v2/reference/rerank>
[deepseek]: <https://api-docs.deepseek.com/guides/thinking_mode/>
[ds-asr-server]: <https://help.aliyun.com/zh/model-studio/paraformer-server-events>
[ds-embed]: <https://help.aliyun.com/zh/model-studio/text-embedding-synchronous-api>
[ds-message-client]: <https://help.aliyun.com/zh/model-studio/qwen-asr-message-client-events>
[ds-message-server]: <https://help.aliyun.com/zh/model-studio/qwen-asr-message-server-events>
[ds-mm]: <https://help.aliyun.com/zh/model-studio/multimodal-embedding-api-reference>
[ds-reasoning]: <https://help.aliyun.com/zh/model-studio/deep-thinking>
[ds-rerank]: <https://help.aliyun.com/zh/model-studio/text-rerank-api>
[ds-tts-client]: <https://help.aliyun.com/zh/model-studio/cosyvoice-client-events>
[g-count]: <https://aistudio.google.com/api-reference/tokens/count-tokens.md>
[g-deprecations]: <https://aistudio.google.com/docs/deprecations>
[g-errors]: <https://aistudio.google.com/docs/troubleshooting.md>
[g-image-gc]: <https://aistudio.google.com/docs/image-generation.md?generate-content=true>
[g-image-generation]: <https://aistudio.google.com/docs/image-generation>
[g-interactions]: <https://aistudio.google.com/api-reference/interactions-api>
[g-live]: <https://aistudio.google.com/api-reference/live>
[g-live-guide]: <https://aistudio.google.com/docs/live-api/capabilities>
[g-livex]: <https://aistudio.google.com/docs/live-api/live-interactions.md>
[g-models]: <https://aistudio.google.com/api-reference/models>
[g-omni]: <https://aistudio.google.com/docs/omni.md>
[g-sig-gc]: <https://aistudio.google.com/docs/thought-signatures.md?generate-content=true>
[g-speech-gc]: <https://aistudio.google.com/docs/speech-generation.md?generate-content=true>
[g-thinking-x]: <https://aistudio.google.com/docs/whats-new-gemini-helium.md?generate-content=true>
[g-video]: <https://aistudio.google.com/docs/video>
[gemini]: <https://aistudio.google.com/api-reference/generate-content>
[glm]: <https://docs.z.ai/guides/llm/glm-5.4>
[imagen]: <https://aistudio.google.com/docs/imagen>
[interactions]: <https://aistudio.google.com/api-reference/interactions.openapi.json>
[kimi]: <https://platform.kimi.com/docs/api/chat>
[mcp-index]: <https://modelcontextprotocol.io/specification/2026-07-28>
[mcp-legacy]: <https://modelcontextprotocol.io/specification/2025-11-25/basic/transports>
[mcp-tools]: <https://modelcontextprotocol.io/specification/2026-07-28/server/tools>
[minimax]: <https://platform.minimax.io/docs/guides/text-generation>
[oa-calls]: <https://developers.openai.com/api/reference/resources/realtime/subresources/calls/methods/create>
[oa-compact]: <https://developers.openai.com/api/reference/resources/responses/methods/compact>
[oa-compaction-guide]: <https://developers.openai.com/api/docs/guides/compaction>
[oa-count]: <https://developers.openai.com/api/reference/resources/responses/subresources/input_tokens/methods/count>
[oa-deprecations]: <https://developers.openai.com/api/docs/deprecations>
[oa-edits]: <https://developers.openai.com/api/reference/resources/images/methods/edit>
[oa-fork]: <https://developers.openai.com/api/reference/resources/live/fork-websocket>
[oa-image-generation-guide]: <https://developers.openai.com/api/docs/guides/image-generation>
[oa-live-model]: <https://developers.openai.com/api/docs/models/gpt-live-1>
[oa-live-rtc]: <https://developers.openai.com/api/docs/guides/voice-webrtc>
[oa-live-side]: <https://developers.openai.com/api/reference/resources/live/sideband-websocket>
[oa-live-ws]: <https://developers.openai.com/api/reference/resources/live/primary-websocket>
[oa-models]: <https://developers.openai.com/api/reference/resources/models/methods/list>
[oa-resp-obj]: <https://raw.githubusercontent.com/openai/openai-python/main/src/openai/types/responses/response.py>
[oa-resp-usage]: <https://raw.githubusercontent.com/openai/openai-python/main/src/openai/types/responses/response_usage.py>
[oa-rtserver]: <https://developers.openai.com/api/reference/resources/realtime/server-events>
[oa-saying]: <https://developers.openai.com/api/docs/guides/text-to-speech>
[oa-text-delta]: <https://raw.githubusercontent.com/openai/openai-python/main/src/openai/types/responses/response_text_delta_event.py>
[oa-text-done]: <https://raw.githubusercontent.com/openai/openai-python/main/src/openai/types/responses/response_text_done_event.py>
[oa-transcriptions]: <https://developers.openai.com/api/reference/resources/audio/subresources/transcriptions/methods/create>
[oa-translating]: <https://developers.openai.com/api/docs/guides/realtime-translation>
[oa-translations]: <https://developers.openai.com/api/reference/resources/audio/subresources/translations/methods/create>
[oa-websocket-mode-guide]: <https://developers.openai.com/api/docs/guides/websocket-mode>
[openai-chat]: <https://developers.openai.com/api/reference/resources/chat/subresources/completions/methods/create>
[openai-embeddings]: <https://developers.openai.com/api/reference/resources/embeddings/methods/create>
[openai-images]: <https://developers.openai.com/api/reference/resources/images/methods/generate>
[openai-responses]: <https://developers.openai.com/api/reference/resources/responses/streaming-events>
[openai-speech]: <https://developers.openai.com/api/reference/resources/audio/subresources/speech/methods/create>
[openai-videos]: <https://developers.openai.com/api/reference/resources/videos/methods/create>
[or-reasoning]: <https://openrouter.ai/docs/guides/best-practices/reasoning-tokens>
[otel]: <https://opentelemetry.io/docs/specs/otlp/>
[prometheus]: <https://prometheus.io/docs/instrumenting/exposition_formats/>
[responses-create]: <https://developers.openai.com/api/reference/resources/responses/methods/create>
[rfc1928]: <https://www.rfc-editor.org/rfc/rfc1928.txt>
[rfc5424]: <https://www.rfc-editor.org/rfc/rfc5424.txt>
[rfc6455]: <https://www.rfc-editor.org/rfc/rfc6455.txt>
[rfc7578]: <https://www.rfc-editor.org/rfc/rfc7578.txt>
[rfc9110]: <https://www.rfc-editor.org/rfc/rfc9110.txt>
[sse]: <https://html.spec.whatwg.org/multipage/server-sent-events.html>
[tracecontext]: <https://www.w3.org/TR/trace-context/>
[ts]: <https://docs.typesafe.ai/api/system-one.md>
[ts-models]: <https://docs.typesafe.ai/api/list-models.md>

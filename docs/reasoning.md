# 思考协议适配（2026-10-27）

本次按读取到的官方文档逐项核对 DeepSeek、MiniMax、Kimi、GLM、Claude、Gemini、OpenAI Responses 和 OpenRouter。核对记录与内容哈希见 [reasoning-protocol-sources.json](reasoning-protocol-sources.json)。以下是实现范围，不是对所有模型、供应商与账户的在线兼容性承诺。

## 发现的缺口与修复

此前 `openai` 严格转换只允许 `role/content/tool_calls/refusal`，会拒绝 `reasoning_content`；canonical 内容与 Delta 没有思考类型。Messages thinking 块也被拒绝，付费能力校验不认识思考控制，MCP 付费续接显式拒绝 thinking。本次补齐这些相互关联的入口，而不是仅在响应字段白名单中加入一个名字。

同协议原生 JSON/SSE 路径原本可完整转发未知扩展；这不代表编解码器、跨协议转换、JS 协议桥、付费准入和工具续接也支持这些能力。新增测试分别验证了这些边界。

## 逐供应商适配表

这四家 Chat 接口复用 `upstream_protocol = "openai"`，不按模型名称猜测能力，也不维护四份相同的转换代码。

| 供应商/协议 | 请求控制 | 响应与流式 | 多轮/工具续接 |
| --- | --- | --- | --- |
| DeepSeek Chat | `thinking.type`、`reasoning_effort` | `message/delta.reasoning_content` 独立于 `content` | 保留每一轮 assistant reasoning；带 tools 的历史不主动清理 |
| MiniMax Chat | `reasoning_split`、`reasoning_effort` | 分离模式使用 `reasoning_content` | 完整保留 assistant 消息；不强制注入 `reasoning_split`，不剥离原生 `<think>` 标签 |
| Kimi Chat | `reasoning_effort`、`thinking.type`、`thinking.keep: null/"all"` | `reasoning_content`，包括最终 `choices: []` usage | 不删除历史 reasoning；不向始终思考的新模型强行注入 `thinking` |
| GLM Chat | `thinking.type`、`thinking.clear_thinking` | `reasoning_content` | 原样保留历史 reasoning 与顺序，不擅自覆盖 `clear_thinking` |
| Claude / Messages 兼容接口 | `thinking`（包括 adaptive / enabled / disabled / between_tools、显式 budget、display）、`output_config.effort` | thinking、signature、redacted_thinking；`thinking_delta`、`signature_delta` | Messages 编解码与 MCP 续接保留思考块和签名；空 thinking + 非空 signature 不丢失 |
| Gemini generateContent | `generationConfig.thinkingConfig`（includeThoughts / thinkingBudget / thinkingLevel） | 无签名 `thought: true` 文本可与 Chat/无签名 Messages 互转 | 有 thoughtSignature 的历史/工具部分仍要求原生路径，不假造可重放状态 |
| OpenAI Responses | `reasoning.effort/summary/context` 在自身 codec 中保留；单独 effort 可做明确映射 | 原生透传保留 reasoning items / encrypted_content / 原生事件；跨协议桥接时**无签名可见思考**（如 Chat `reasoning_content`）映射为单个 `summary_text` 摘要项（流式为 reasoning_summary 事件序列），历史 reasoning 项可回传并作为 assistant reasoning 走 Chat 上游 | 加密 reasoning items 的跨协议转换仍不支持 |
| OpenRouter Chat 扩展 | `reasoning` 及 Chat 支持的控制 | `reasoning` 别名、`reasoning_details` 数组（含未知元数据）在 Chat 内往返保留 | 结构化 reasoning 不降级成普通文本，不假装等价于其他厂商的签名 |

模型是否接受某一控制仍由实际供应商与模型决定。网关不把 `enabled` 自动改为 `adaptive`，不推断预算，不把“未传参数”改为开/关，不把不同供应商同名数值参数视作完全同义。

## canonical 与流式顺序

新增内容类型：

- `Content::Reasoning { text, signature }`：思考文本；signature 是不透明的 Messages 状态。
- `Content::RedactedThinking(data)`：不透明的 redacted thinking。
- `Content::ReasoningDetails(Vec<Value>)`：Chat 的完整结构化 reasoning_details；保留未知元数据。
- `GenerateRequest.reasoning: Option<ReasoningConfig>`：携带来源协议和经过校验的控制；旧序列化 JSON 缺少此字段时默认为 None。

新增 Delta：`Reasoning`、`ReasoningSignature`、`ReasoningEnd`、`RedactedThinking`、`ReasoningDetails`。思考不会变成 `Text`。支持思考 → 正文 → 再思考 → 正文 → 工具调用的实时转换；JSON 格式只能使用目标协议原生能表示的字段/块顺序。Chat 聚合字段本身不能描述任意块间顺序，不宣称 JSON 转换能恢复流式时序。

Rust 调用方手工构造 `GenerateRequest` 时需要补 `reasoning: None`；穷举匹配 Content/Delta 的插件需要处理新变体。JS 协议适配器收到的 canonical JSON 也可能包含这些类型，不认识时应明确拒绝，不能忽略。

## 控制映射与安全边界

- Chat `reasoning_effort`、Messages `output_config.effort`、Responses 单独 `reasoning.effort` 可做显式映射；不自动重标或夹紧档位。Messages 目标只映射其有意义的 low/medium/high/max。
- Chat / Messages 的显式共同 thinking 配置可原值转换。Kimi keep、GLM clear_thinking、MiniMax reasoning_split、Gemini thinkingConfig、Responses summary/context 没有通用等价项；换协议时返回 Unsupported，不静默丢掉。
- Messages signature/redacted 状态不能被降级成 Chat 普通 reasoning_content，也不能当成 Gemini thoughtSignature。相应跨协议路径明确失败。
- Responses 的加密状态、Gemini 的 thoughtSignature、Interactions 的 thought steps 仍需原生路径或专用适配器。这是未实现的跨协议能力，不应被描述为完整协议对等。Responses **无签名**可见思考例外：跨协议方向上它映射为 reasoning 摘要项（`summary_text`）并可多轮回传；带签名/redacted/结构化状态依旧明确失败，不静默丢弃。
- 不自动开启或转发任意 `anthropic-beta` 实验头。需要 beta opt-in 的旧模型交错思考或 `display: updates` 仍需宿主/自定义适配器显式配置上游头；adaptive/稳定协议事件支持不等于自动启用所有实验能力。
- MiniMax 非分离输出中的 `<think>` 是供应商的原始 content，不做字符串猜测、删改或跨 chunk 标签解析。需要独立字段时显式请求供应商支持的分离输出。
- 空/缺失/null reasoning 不会变成虚构的思考内容；类型错误、冲突别名、finish 后继续思考、signature 后继续写 thinking 都明确报错。

## 计费、观测与计数

思考属于供应商 output token 总量，不把 reasoning token 再加到 completion/output 总量一次。现有缓存与用量语义不变。付费准入允许有总输出 cap 的已验证思考控制及文本思考历史，但仍拒绝 hosted tools、未知非 token 收费能力和未经证明的结构化 reasoning_details。MCP 续接追加原始 assistant 消息，不用最终客户端投影视图重建上游历史。

首内容观测包含非空思考、签名/加密思考输出；不会把只输出思考的响应记录成一直没有内容。本地 tokenizer 尚无可验证的思考/签名模板计数能力，因此显式 Unsupported，而不是漏算或 panic；官方原生 count 接口仍可走原生请求。

## 验证与剩余工作

- `src/kernel/tests/reasoning.rs`：16 项专项测试，覆盖供应商控制、历史保留、JSON 转换、3×3 owned/fused 流式矩阵、签名/脱敏/空文本、结构化扩展、非法控制、计费准入及每个 UTF-8/SSE 切分点。
- `src/embed/tests/reasoning.rs`：本地 HTTP 上游验证四家控制与历史透传，以及 Messages ↔ Chat 的 JSON/分片 SSE 转换。
- server_tools conversation 单元测试：付费模式 Chat 和 Messages 的思考历史、签名和工具结果续接。
- 运行项目原有内核测试及 workspace 编译/功能组合检查，保证普通文本、工具、多模态、账单路径没有因新增 canonical 类型回归。

未使用真实供应商 API Key，未进行付费在线调用；官方文档契约 + 本地模拟/回归通过不等于全部线上模型已验证。尚未实现的加密/签名跨协议映射保持显式失败，不能在部署中误认为自动兼容。

### 本机验证结果

最终代码全 workspace 回归：**1,025 通过、0 失败、9 忽略**；workspace 全目标严格 Clippy、格式检查及内核九种零/单/多协议功能组合的严格 Clippy 全部通过。命令与汇总见 [reasoning-validation.json](reasoning-validation.json)。忽略的用例不计作通过；未进行真实付费模型调用。

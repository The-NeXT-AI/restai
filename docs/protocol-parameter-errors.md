# 网关宽松转换与严格模式对照

2026-12-23 · [46 个适配器和各自的官方文档](protocol-recheck-2026-12-23.md) · [官方资料索引及摘要校验值](protocol-recheck-2026-12-23.sources.json)

[默认宽松转换](#默认宽松转换) · [新增适配](#本次补齐) · [生成](#严格模式下的生成参数) · [图片、音频与检索](#图片音频与检索) · [实时及资源](#实时会话与资源操作) · [共享校验](#共享校验) · [转换字段索引](#转换字段索引) · [测试](#验证)

## 默认宽松转换

[最新逐协议清单](protocol-loose-errors.md)列出 46 个协议在默认模式下仍会失败的条件、降级后的返回值和验证结果。下文严格模式清单供选择保真转换时查阅。

前台跨协议请求的 `store:true` 会降为无状态，不创建可续用的资源。多个有效输出上限取最小值。无法保留权限限制时跳过可选托管工具，不转成不受限制的调用。普通图片的 URL 交付偏好可退回内联数据，未指定格式的 OpenAI 语音转 Gemini 时返回 WAV。Cohere 向量用途先取请求和路由配置，均未指定时采用 `search_document`。

当 `client_protocol` 和 `upstream_protocol` 不同时，网关默认按实际选中的上游转换。五种内置文本协议覆盖 20 个跨协议方向。原生路径继续透传厂商扩展。自定义协议沿用自身编解码器。需要旧行为时，在 TOML 顶部、首个表之前设置 `strict_protocol_conversion = true`。Rust 的 `GatewayConfig`、`Config` 和 `ClientConfig` 也提供该字段。使用完整结构体字面量的调用方需要补上字段或使用 `..Default::default()`。HTTP 策略也可用 `compatible_conversion() = false` 单独收紧推理路由。

请求先执行显式的 `request_fields` 规则。其余选项优先保留或等价映射，再使用网关可以执行的本地处理。文本请求的未知顶层扩展和部分设置容器内的未知键会被省略。不会递归删除 JSON Schema、函数实参、工具结果或正文里的同名键。开启 debug 日志后，可查看转换时省略或近似处理的设置名称，未知键统一记为 `vendor_extension`，不打印字段值。规则见[文本转换](../src/kernel/src/protocol/compatibility/request.rs)、[媒体与检索](../src/kernel/src/protocol/operations/compatibility.rs)和[实时设置](../src/kernel/src/protocol/realtime/conversion/settings.rs)。

| 来源或目标 | 默认处理 |
| --- | --- |
| Chat | `n > 1` 只请求一条结果。省略 `prediction`、`logit_bias` 和普通消息的 `name`，保留工具结果名称。Google 支持范围内的 `seed`，GenerateContent 还支持两项采样惩罚。Chat 和 Responses 间保留 token 概率、共享缓存控制和元数据。 |
| Responses | `summary` 的具体长度在支持摘要的目标上转为 `auto`，Chat 仅保留推理强度。跳过专有 `include`、`reasoning.context`、截断和上下文压缩偏好。历史推理保留可见摘要，去掉密文。 |
| OpenAI → 其他厂商 | 省略无法实现的 token 概率、缓存提示、非通用服务等级和附加元数据。Messages 优先用 `metadata.user_id`，缺失时使用 `user`。已有的停止词本地处理仍适用。 |
| Messages | `top_k` 转到 GenerateContent，其他目标省略。跳过诊断、加速与思考展示偏好。完整函数定义可直接使用，私有签名和遮蔽块不发往目标。转到 Sonnet 5.6 和新版官方 Messages 入口时省略不适用的采样参数。 |
| GenerateContent 和 Interactions | 归一化 GenerateContent 字段别名，保留双方支持的安全设置、标签和种子。多候选缩减为一条，跳过不支持的概率、采样和显示偏好。正数思考预算转到 Interactions 时按档位近似，保留单独的输出上限。 |
| 图片、语音 | 仅在已有转换路径中处理特定选项。优先保留精确尺寸，无法匹配的像素尺寸使用目标默认值。省略质量、风格等提示。OpenAI Speech 发往 Gemini 时忽略语速提示，支持风格指令的目标保留指令。 |
| 向量和重排 | 跳过用户追踪字段。Cohere 转到 DashScope 时忽略调度优先级和相关片段请求，保留原文回填、排序数量、维度与长度校验。 |
| Realtime ↔ Gemini Live | 忽略不支持的采样、附加元数据和可选语速，保留路由输出上限、音频格式和手动回合要求。 |
| 固定服务端工具入口 | 未知顶层提示不阻塞工具流程，仍要求显式正数输出上限。禁止混用托管工具和服务端工具。动态调度的工具入口在选定目标前仍使用源协议校验。 |
| JavaScript 插件 | `restai:protocol.convertRequest` 的内置文本跨协议调用使用宽松策略。显式调用 `decodeRequest`、`encodeRequest` 时保留各自的校验。 |
| 远端计数 | 跨协议计数先按目标投影，再移除与计数无关的生成参数。原生计数和本地分词器继续执行各自的校验。 |

仍会拒绝无法恢复的输入和明确的执行约束。例如未解析的历史 ID、缓存正文引用、涉及权限的 `safeguards`、无法执行的安全策略、非法或低于目标最低值的输出上限、不能保留的媒体或工具引用。共享凭证不自动授权托管搜索。上游错误、真实用量、权限和限额检查照常生效。省略可选参数不会触发重试，也不会伪造概率、引用或费用。

下文保留此前审计的逐字段原因。**下列表格描述严格模式和底层编解码器的限制。默认模式以上表的降级行为为准。** 网关的本地停止词等补偿只在具有该处理步骤的入口生效。

## 本次补齐

| 来源与目标 | 原先会失败的请求 | 现在的行为 |
| --- | --- | --- |
| Chat ↔ Responses | 文本、图片、文件上的 `prompt_cache_breakpoint` | 保留对应内容块和顺序、`explicit` 模式与单块 TTL，未指定 TTL 时继承请求设置。只支持双方共有的输入块。[Chat 参数](https://developers.openai.com/api/reference/resources/chat/subresources/completions/methods/create) |
| Chat → Responses | `stop` 和 `logprobs` 同开 | 网关在完整 JSON 和 SSE 上按 UTF-8 字节匹配。停止词切入 token 时返回可见文字，只保留完全可见且可对齐 token 的概率。截断不改变供应商用量。超过 4 条的转换请求发往 Chat 或 Google 时也本地执行，最多 64 条。 |
| Chat 历史 → Responses | `messages[].refusal`、空 `audio`、空 `name`、空 `web_search_options`、全零 `logit_bias` | 拒答独立编码。仅对合法 token ID 的零偏置和确实未设置的选项作空操作。Chat 编码可分别输出结构化内容、调用和工具结果。 |
| Responses → 文本协议 | `tools:null`、`conversation:null`、`previous_response_id:null`、`prompt:null`、`storage_routing:null`、`context_management:null`、`image.context_compression:auto`、正整数 `max_tool_calls` | 仅转换自定义函数。[内置工具额度](https://developers.openai.com/api/reference/resources/responses/methods/create)在此路径没有计数对象。有托管工具仍拒绝。历史 `output_text.logprobs` 校验后不拼进下一轮输入。 |
| Responses、Messages、Google | `reasoning.generate_summary`、`context:auto`、`summary:auto`、`thinking.display`、`includeThoughts` | 旧摘要名归一。Claude 使用自适应思考和 `summarized/omitted`，Responses 使用自动摘要或不请求摘要。仅映射偏好，签名及加密历史仍有下述限制。 |
| 五种文本协议 | 明确选择标准服务等级 | OpenAI `default`、Claude `standard_only`、Google `standard` 互转。保留单独的计量检查，响应仅报告实际等级。 |
| [Gemini](https://ai.google.dev/api/generate-content) 与 Live | `generation_config`、`system_instruction`、`tool_config`、`function_declarations`、`inline_data`、`file_data`、`response_format`、`thinking_config`、`client_content` 等 | 按 [ProtoJSON 字段名规则](https://protobuf.dev/programming-guides/json/)逐层处理已知容器。[完整别名表](../src/kernel/src/protocol/google_fields.rs)也覆盖计数、语音、图片和计量。标签、Schema、函数参数与结果不改名。同一属性两种拼写并存时拒绝。 |
| Gemini → 其他文本协议 | `_responseJsonSchema`、函数模式省略或 `MODE_UNSPECIFIED`、关闭情感与公民问答、纯文本的媒体分辨率 | 旧字段归一，模式按 AUTO 处理。只有无媒体时才忽略合法的显式分辨率。禁止工具时允许 `parallel_tool_calls:false`。 |
| Interactions → Chat、Responses、Messages | `stream_function_call_arguments:true` | 使用已有工具参数增量事件，不把 Google 专有键写给其他服务。具体分块仍取决于上游。 |
| Realtime ↔ Gemini Live | `max_output_tokens:"inf"`、显式关闭降噪或转录、`speed:1`、单次响应重申会话设置、Live 下划线字段 | 保留路由硬上限。只有生效值相同才接受对不可变会话的重复设置。 |
| OpenAI 图片生成和编辑 ↔ Gemini | `response_format:null`、生成时 `store:false`、精确 1K 和 2K 尺寸 | 按[模型尺寸表](https://aistudio.google.com/docs/image-generation.md?generate-content=true)和 [GPT Image 像素限制](https://developers.openai.com/api/reference/resources/images/methods/generate)取交集。支持新版和旧版格式，见[尺寸映射](../src/kernel/src/protocol/operations/image_options.rs)。反向非正方形转换要求能确定源模型。 |
| OpenAI Speech → CosyVoice、原生 TTS WS | 默认或显式 `mp3`、`opus` | 直接请求[供应商编码](https://help.aliyun.com/zh/model-studio/cosyvoice-client-events)，验证 MP3 层三帧或 Ogg Opus 页、边界和时长。保留响应字节限制，计费仍取供应商字符数。 |
| Gemini Speech → OpenAI Speech、CosyVoice | `responseFormat.audio.mimeType`、`sampleRate` | 用 Rust 已有采样转换器处理 [L16、WAV、G.711](https://aistudio.google.com/docs/speech-generation.md?generate-content=true)。PCM/WAV 支持 8、16、24、48 kHz。μ-law 和 A-law 以 8 kHz 输出。 |
| Transcriptions → Paraformer | `response_format:srt/vtt` | 按[最终句时间戳](https://help.aliyun.com/zh/model-studio/websocket-for-paraformer-real-time-service)排序、转义并生成字幕。临时假设不出现在最终文件中。缺结束时间或倒序时拒绝生成该字幕。 |
| Cohere Rerank → DashScope | `top_n` 大于文档数、`priority:0`、`relevant_spans.enabled:false`、`return_documents:true` | 按文档数取上限，校验返回索引，按请求还原原始文档及元数据。仅要求返回原文时保留对应数据并预留内存。[Cohere](https://docs.cohere.com/v2/reference/rerank) · [DashScope](https://help.aliyun.com/zh/model-studio/text-rerank-api) |
| Responses 输入列表 | `include` 和 `include[]` | 统一为重复的数组查询键，保留值和顺序。 |

## 严格模式下的生成参数

### openai

| 参数与条件 | 原因 |
| --- | --- |
| `n` 不为 1 | 跨协议只维护一条生成、停止、工具调用和用量序列。重复发请求会改变费用、随机性和副作用。 |
| `max_tokens` 与 `max_completion_tokens` 同时设置，或上限小于 1 | 两种上限来源冲突，不能替调用者选择。转 Responses 还要求至少 16，抬高上限会放宽预算。 |
| `modalities` 含非文本、非空 `audio`、`messages[].audio` | 联合文本和音频生成、历史音频 ID 和音色依赖模型。独立 TTS 不能复现同一次生成。 |
| `prediction` | 目标没有预测解码及接受和拒绝 token 的统计，不能当普通提示词使用。 |
| `logit_bias` 有非零值 | token ID 和词表绑定，网关拿不到采样前 logits。 |
| `web_search_options`、非 function 的 `tools[].type`、`tool_calls[].type`、托管工具选择 | 需要提供商实际搜索、运行工具、返回引用和计量。 |
| 非 tool/function 角色的 `messages[].name` | 目标缺少参与者标识。改写正文会改变输入和分词。 |
| `functions` 与 `tools`、`function_call` 与 `tool_choice` 或 `tool_calls` 混用，旧函数结果没有对应调用 | 调用身份或优先级不唯一。历史拒答仅限 assistant，拒答块与同名属性不能重复。 |
| `seed` → Responses、Messages | 缺少对应随机种子字段。Google 目标仅接受有符号 32 位整数。 |
| `frequency_penalty`、`presence_penalty` 非零 → Responses、Messages、Interactions | 无对应采样算子。Chat 和 GenerateContent 可互转，范围为 −2 到 2。 |
| `logprobs:true`、`top_logprobs` → 非 OpenAI | 目标不能提供两种 OpenAI 接口共用的逐 token 候选数据。Chat 中 `top_logprobs` 必须启用 `logprobs`，候选数 0–20。 |
| `stop` 空串、单条超过 4096 字节、超过 64 条 | 超出本地匹配边界。直接调用 Responses 编码器仍拒绝非空 `stop`，本地截断由网关执行。 |
| `stream_options` 中其他键、非布尔的 `include_usage` 或 `include_obfuscation` | 只识别这两种流设置。严格计量还需要上游最终用量。 |

### openai-responses

| 参数与条件 | 原因 |
| --- | --- |
| 非空 `conversation`、`previous_response_id`、`input[].type:item_reference`、`prompt` | 服务端会话、历史项、模板和版本无法从当前请求还原。 |
| `store:true`、`background:true`、`background_options`、`storage_routing` | 持久化、异步取回、继续执行和存储位置需要原生资源生命周期。 |
| `truncation:auto`、非空 `context_management`、`image.context_compression:enabled/disabled` | 上游决定上下文窗口、历史压缩与图像表示。网关无法等价预测保留哪些内容。 |
| `access_programs`、非函数工具、非 message/function_call/function_call_output/可见 reasoning 的输入项 | 专属能力、执行环境和事件类型无通用表示。 |
| `include[]` 除 `message.output_text.logprobs` 以外的值 | 搜索结果、代码输出、加密推理等均需供应商原始数据。`max_tool_calls` 不能替代这些工具。 |
| `reasoning.context:current_turn/all_turns`、`reasoning.experimental`、`reasoning.summary:concise/detailed` | 需要控制历史范围或摘要粒度。`auto` 仅向支持可见摘要的目标转换，Chat 没有对应的官方摘要请求字段。 |
| `reasoning.generate_summary` 与 `summary` 同时有值、非空 `encrypted_content`、无可见摘要或未完成的历史 reasoning | 两种摘要配置冲突，或缺少可回放的最终可见内容。 |
| `stream_options` 非流式使用、`include_obfuscation` 之外的项 | 目标流契约不同。`text.format` 仅接受文本、JSON 对象或可表示的 JSON Schema。 |
| `prompt_cache_options.prewarm:true`、非空 `comparison_response_id`、请求级 `ttl:12h` → Chat | 缓存预热、命中比较及写入时间由原服务保证。请求级 Chat TTL 与内容块 TTL 分别校验。 |

### 两种 OpenAI 文本接口的共同限制

| 参数与条件 | 原因 |
| --- | --- |
| `store:true`、`moderation` → 不具有该能力的目标 | 转换路径不能提供存储承诺或执行同样的输入输出审核策略。 |
| `user`、`safety_identifier`、`prompt_cache_key`、`prompt_cache_retention`、`prompt_cache_options`、`prompt_cache_breakpoint` → 非 OpenAI | 用户标识、滥用追踪、缓存隔离、保留期和断点是独立契约，不能互相替代。 |
| `metadata` → 非 OpenAI | 只有 `metadata.user_id` 可带给 Messages。Google 标签另有字符集、数量与可见性限制。 |
| `service_tier:flex/priority/scale/fast` → 非 OpenAI | 不同平台的调度、配额和计价不同。名称相同也不能保证相同购买条件。 |
| `prompt_cache_breakpoint` 在非共享输入块、非 `explicit` 模式、无效 TTL、重复或悬空 | 断点必须绑定原位置。不能移到相邻块，不能把供应商缓存时长解释为本地缓存。 |
| `tools[].strict`/`parameters` 类型错误、`allowed_tools` 空或引用未知函数、无法识别的 `tool_choice` | 无法建立确定的工具集合或合法参数结构。 |
| `messages[].content`、`input[].content` 中的音视频、文件与引用 | 见共享媒体约束。历史 `output_text.logprobs` 只允许合法 assistant 历史，不能冒充新输出的概率。 |

### anthropic

| 参数与条件 | 原因 |
| --- | --- |
| 缺 `max_tokens`、`thinking.budget_tokens` 小于 1024 或不小于输出上限、手动预算配合错误的思考类型 | 必须留出答案预算。不能擅自提高输出上限。 |
| `temperature`、`top_p`、`top_k` → 2026-10-21 版 Messages 或 Sonnet 5.6 | [目标接口](https://platform.claude.com/docs/en/api/messages/create)不接受这些抽样设置。旧版 `top_k` 仅可转 GenerateContent。 |
| `thinking.type:enabled/disabled`、`budget_tokens`、`tool_choice.type:any/tool`、末条 assistant 预填 → Sonnet 5.6 | 该模型限定自适应推理、可用工具模式和结尾角色。 |
| `thinking.display:titles`、`clear_thinking`、`keep`、签名思考、`redacted_thinking` | 需要模型生成标题或控制隐藏状态。不能合成、解密或丢弃签名。`display:omitted` 向不支持隐藏控制的目标也有限制。 |
| `safeguards`、`inference_geo`、`speed:fast` | 分别要求供应商权限分类器、地域承诺、专属推理速度。关闭或空置的可省选项与活跃策略分开判断。 |
| `container`、`diagnostics.previous_message_id` | 依赖服务端容器和既有消息的缓存记录。 |
| `tools[].defer_loading:true`、`tool_reference`、`tool_search_tool_result`、非 custom 的供应商工具 | 工具搜索、延迟发现和服务端执行没有对应调用。只有完整声明的客户端函数可转。 |
| `metadata` 除 `user_id` 之外的键、非 `auto/standard_only` 服务等级 | Messages 没有对应字段。`user_id` 最多 512 字符。 |
| `cache_control` 非 `ephemeral` 或 TTL 非 `5m/1h` | 超出接受的缓存格式。合法提示也不保证跨供应商保留缓存命中与计费。 |
| 非文本 system、未识别的 `citations`、`tool_result.content` 中不可映射的媒体、声明在不允许角色上的文档 | 目标不支持原始块或来源结构。新版 Messages 另检查用户输入块和助手文档位置。 |

### gemini

| 参数与条件 | 原因 |
| --- | --- |
| `cachedContent`、`continuationToken`、`store:true` | 需要 Google 已创建的远端内容、继续执行状态或存储。 |
| `generationConfig.candidateCount` 不为 1 | 多条候选及独立结束状态无法由单个网关回答表示。 |
| `responseLogprobs:true` 或非零 `logprobs` | Google 的候选序列、token ID 和分值结构没有当前转换所需的等价表示。 |
| `enableEnhancedCivicAnswers:true`、`enableAffectiveDialog:true`、有媒体时的显式 `mediaResolution` | 需要特定推理能力或媒体预处理，不能靠额外提示词保证。 |
| 文本路由上的 `speechConfig`、`imageConfig`、`audioTranscriptionConfig`、`translationConfig`、非纯文本 `responseModalities` | 这些配置改变生成任务或输出媒体。应使用相符的专门操作或原生路由。 |
| `responseFormat` 混用旧 `responseMimeType/responseSchema/responseJsonSchema/responseModalities`，或两个 schema 同时存在 | 同时选择两套输出规范，无法确定哪一套生效。非文本和 JSON 之外的 MIME 需要对应操作。 |
| `generationConfig.topK` → OpenAI 或 Interactions | 目标缺少等价采样限制，不能换成 `top_p`。 |
| `thinkingConfig.thinkingBudget` 除 −1 以外 → Interactions | Interactions 只提供档位。显式关停和固定预算都不能由一个档位保证。 |
| `safetySettings` 的 `BLOCK_NONE` → Interactions，未知分类、重复分类、目标没有的阈值 | `OFF` 与 `BLOCK_NONE` 产生不同的安全评估信息，禁止替换。 |
| `safetySettings`、`labels`、`cacheControl:OFF`、非标准 `serviceTier` → 非 Google | 对方没有相同安全分类、标签、禁止写缓存或计费等级。标签上限 64 对，键值最多 63 字符。 |
| `tools` 中搜索、地图、代码执行、URL 上下文、文件检索、计算机使用、MCP 等，非函数调用的 `toolConfig` | 这些工具由 Google 托管，涉及网络权限、状态、费用或引用。 |
| `parts[]` 中执行结果、媒体处理指令、供应商工具块及专用元数据，无法匹配名称的 `functionResponse` | 目标不能表达相应内部结构或无法安全关联调用。 |
| 从其他协议转入的非文本或历史中间插入的 system、拒答块、无法回放的思考块 | 将中间指令移到开头会改变作用域，拒答和推理不能冒充普通文本。 |

### gemini-interactions

| 参数与条件 | 原因 |
| --- | --- |
| `agent`、`agent_config`、`environment`、`environment_id`、`webhook_config` | Agent 运行环境、权限、回调不是无状态模型生成。 |
| `previous_interaction_id`、`continuation_token`、`store:true`、`background:true` | 依赖交互生命周期。不能通过重发当前消息恢复远端执行。 |
| 读出的 `id/status/created/updated` 直接写回、混用普通内容和步骤、非支持的步骤类型 | 输出快照与创建输入契约不同。转换仅识别普通输入、可映射的模型或用户步骤和函数调用链。 |
| `function_result.result` 为媒体列表等非字符串、非对象的值 | 跨协议缺少相同的媒体结果和调用关联。 |
| `response_format` 多项、非文本、与旧格式冲突，`response_modalities` 非纯文本 | 不具备多模态输出组合的等价消息结构。 |
| `generation_config.image_config/video_config/transcription_config/structured_speech_config` | 属于专门操作。普通文本路由没有对应响应体。 |
| `generation_config.stream_function_call_arguments:true` → GenerateContent | 不能要求目标在函数完成前提供参数片段。 |
| `safety_settings[].method:severity` → GenerateContent | 概率和严重度判定不可互换。标签、缓存、等级转出 Google 时同上。 |
| 非 function 工具、无法表示的 `generation_config.tool_choice`、提供商私有文件或思考状态 | 需原生工具和资源。转入 Google 时，直接 Rust 编码器不能保证串行工具调用，网关转换路径可对实际输出执行串行限制。 |

## 图片、音频与检索

以下是严格转换的限制。默认模式对图片、语音和检索选项的处理见[宽松转换](#默认宽松转换)。

| 来源协议 | 仍会拒绝的参数或组合 | 原因 |
| --- | --- | --- |
| `openai-images` | `n` → Gemini 不为 1，→ Imagen 不在 1–8，非整数 | 目标生成数量限制。拆单会产生独立计费和部分失败。 |
| `openai-images` | `size` 没有模型对应尺寸、未识别的目标模型、显式背景或格式 → Imagen | 裁剪、拉伸、缩放会改变交付物。相同宽高比不保证相同像素数。 |
| `openai-images` | `stream:true`、`partial_images` 非零、非默认 `quality/moderation`、`store:true` | 渐进图像、生成质量、审核策略、托管存储需要上游能力。 |
| `openai-images` | `output_compression`、`output_format:webp`、`style`、`complexity`、`frame_count`、`frame_duration_ms`、`svg`、`reasoning`、`safety_identifier`、`user` | 缺少对应编码质量、矢量与帧语义、推理控制或身份字段。 |
| `openai-images` | `response_format:url` 与实际内联资产不符，或请求内联却只收到 URL | 响应阶段需要可授权的持久对象地址或受控下载能力。网关不创建虚假 URL，也不自动抓取任意地址。 |
| `openai-image-edits` | 除共享图片选项外的 `mask`、`markup`、`input_fidelity`、`file_id`、`previous_request_id`、`encrypted_edit_state` | 像素级选择、保真度约束、文件归属和可恢复编辑状态只能由原服务处理。 |
| `openai-image-edits` | `n` 不为 1、远端 `images[].image_url`、非内联结果、超过 16 张、非 PNG/JPEG/WebP 上传 | 编辑桥只接受有界内联输入和单个结果。multipart 与 JSON 共用转换约束。 |
| `gemini-images` | `responseFormat.image.delivery` 为远端资源、非 PNG/JPEG、无确定尺寸或目标模型不支持自定义尺寸 | 缺少资产托管或精确像素映射。若无法识别源模型，只对表中共同的正方形尺寸转换。 |
| `gemini-images` | 多轮、非 user 角色、多段交错编辑提示、签名、非图片模态、同时使用新版及旧版图片设置 | 单次生成或编辑请求不能复现原始对话与多模态状态。 |
| `gemini-images` | 透明背景转到未验证透明能力的模型，或 OpenAI 显式背景转到 Nano Banana 3 之外，透明 JPEG、强制不透明 PNG 的冲突配置 | 通道、透明度和目标可用的配置组合不同。 |
| `imagen-images` | `instances` 非单项、额外实例字段、`parameters` 除 `sampleCount` 外的控制、需要转换的远端资产 | 兼容层只映射单条提示和内联结果，历史服务的可用性另计。 |
| `openai-speech` | → Gemini 的默认 MP3、`mp3/opus/aac/flac`，非 1 倍 `speed`、非 24000 的 `sample_rate`、`stream:true`、`stream_format:sse` | Google 桥只承诺 24 kHz PCM/WAV，不能把其他格式作为 PCM 返回。CosyVoice 的直接编码能力与此路径分开。 |
| `openai-speech` | 未映射的 OpenAI 内置 `voice`、自定义音色对象、旧目标上的 `instructions` | 不同供应商的音色身份不共享，指令要求目标有独立风格字段。可在路由配置音色映射。 |
| `gemini-speech` | 非单个用户回合、混合模态、`multiSpeakerVoiceConfig`、多个风格块、目标不接受的 `speechMetadata.style`、非内联 `delivery` | 多说话人、段落风格和资产托管缺少一对一表示。 |
| `gemini-speech` | `AUDIO_MULAW/AUDIO_ALAW` 搭配非 8 kHz、非受支持的采样率或编码、缺失或错误的 PCM/WAV 声明 | 目标音频格式和字节布局必须可验证。 |
| `openai-transcriptions` | → Paraformer 的 `response_format:verbose_json/diarized_json`、`stream:true`、压缩音频、无采样率的裸 PCM、不完整样本、WAV 与显式采样率不符 | 不能编造说话人、语言、逐词分数。HTTP 桥需要按准确样本数控制持续时间和计量。 |
| `openai-translations` | 仅原生文件翻译，不能指定 ASR 或 TTS 作为等价后端 | 转录不包含翻译步骤及其语言保证。 |
| `dashscope-asr-ws` | `parameters.format` 非 pcm、非单声道、`sample_rate` 不在 8/16/24/48 kHz、非 context 的初始输入、非法任务 UUID、任务中重配 | 原生 WS 按 PCM 帧验证时长、预算和任务边界。HTTP WAV 由网关事先拆头。 |
| `dashscope-tts-ws` | 非 pcm/mp3/opus 的原生任务，空 `voice`、非 PlainText、`enable_ssml:true`、缺少文本、格式和音频不符 | 原生流要求能连续检查时长和计量。HTTP WAV 走 PCM 后本地封装，无需原生 WS 发送 WAV。 |
| `dashscope-tts-ws` | HTTP 桥 `speed` 超出 0.5–2、`sample_rate` 不在 8000/16000/22050/24000/44100/48000、`aac/flac`、`stream:true` 或 SSE | 超出供应商编码或速率能力。HTTP 桥等待可信终态后一次交付。 |
| `openai-embeddings` | token ID 数组、空输入、`encoding_format` 非 float/base64、非正维度、`user` 等未映射字段 | 不同分词器不能直接复用数字 ID。用户标识与维度由供应商决定。 |
| `cohere-embeddings` | 转入时缺 `input_type`，或非 search_document/search_query/classification/clustering，文本超过 96 项，维度不在模型清单 | 查询和建库向量用途不同。可配置明确默认用途。[模型维度](../src/kernel/src/protocol/operations/embeddings.rs)不能靠截断近似。反向任务向量没有 OpenAI 等价输入。 |
| `dashscope-embeddings` | v1/v2 超过 25 条、v3/v4 超过 10 条、Qwen3.7 文本模型超过 20 条、按多模态路由发送多条文本 | 批量上限与融合行为不同。返回索引缺失、重复、越界或向量维度不一致也拒绝。 |
| `cohere-rerank` | `priority` 非零、`max_tokens_per_doc`、开启 `relevant_spans`、`rank_fields` 等额外排序字段 | 无相同调度器、分词器、模型相关片段归因或字段权重。只可按文档文本重排。 |
| `dashscope-rerank` | 空 `query/documents`、没有文本的文档、非正 `top_n`、非布尔 `return_documents`，以及重复或越界索引、非法分数 | 无法生成可信排序或正确绑定原始文档。供应商 token 用量不能换算成 Cohere search_units。 |

注意 HTTP 语音桥已有的兼容行为。未映射的可选 ASR `prompt`、`temperature`、逐词时间戳和部分语言提示，以及 TTS 扩展键，可能被过滤。能发出请求不代表这些选项生效。要求原样执行时请走对应的原生端点。

## 实时会话与资源操作

默认模式会省略部分实时采样与显示偏好。资源操作保持原有约束。

| 来源协议 | 仍会拒绝的参数或组合 | 原因 |
| --- | --- | --- |
| `openai-realtime` → Gemini Live | `session.type` 非 realtime、模型与路由不一致、首次设置后修改已有配置、每次 `response.create` 的参数与会话不同 | 上游 setup 建立后不可改写。单次请求支持重申相同的 `output_modalities`、`instructions`、`tool_choice`、生效后的 `max_output_tokens` 与 `conversation:auto`。 |
| `openai-realtime` → Gemini Live | 非空 `turn_detection`、主动降噪、输入转录、非 1 倍速、不可映射音色、PCM 非 24 kHz、音频和文本同时输出 | 自动端点检测和音频处理能力不同。手动回合支持 PCM16 和 G.711。 |
| `openai-realtime` → Gemini Live | 强制工具选择、非函数或严格工具、历史插入 `previous_item_id`、不能撤回的已发音频、重叠生成或取消错误的响应 ID | 缺少等价工具保证、历史修改和独立并发响应生命周期。 |
| `gemini-live` → Realtime | `automaticActivityDetection.disabled` 未显式为 true、重复 setup、`candidateCount` 非 1、非单项 TEXT/AUDIO、非正输出上限 | 必须能明确每回合的开始、结束和唯一输出。 |
| `gemini-live` → Realtime | `audioStreamEnd:true`、无 `activityStart` 的音频、混合输入、非 user 文本、未完整返回并行 `functionResponses`、工具 Schema 重复 | 音频暂停与回合结束含义不同。工具结果必须关联到未完成调用。 |
| `openai-responses-ws` | 原生响应流关联、非法流 ID、严格计量下缺少逐流用量的多路并发 | 多个生成不能共用一笔无法归属的用量。非 HTTP Responses 转换路径。 |
| `openai-live` | 未授权会话、回放、分支及关联资源 | 需要原生宿主状态，没有跨协议会话转换。 |
| `gemini-live-interactions` | 旧 Live 的 setup 不能代替独立交互握手 | 只走同协议会话。没有额外通用生成参数白名单。 |
| `openai-realtime-calls` | multipart 中缺少有效 `sdp`、重复或额外部件、`session.type` 非 realtime、无固定模型 | WebRTC 协商依赖原始 SDP，网关只绑定受控模型。 |

以下为[操作和查询规则](../src/kernel/src/protocol/operations/mod.rs)。表中逐项列出可转发的查询键，未列出的查询键会被拒绝。查询串最多 4096 字节、32 对键值、单值 512 字节，`limit` 为 1–100。普通资源 ID 长度 1–256，只允许 ASCII 字母、数字、下划线和连字符。涉及所有权的资源必须先获授权。模型与路径由路由绑定。

| 协议 | 查询键或必需条件 | 其余值为何不能本地处理 |
| --- | --- | --- |
| `openai-response-get` | `include`、`include[]`、`stream`、`starting_after`、`include_obfuscation` | 取回、续读依赖原响应和事件序号。`stream` 只能出现一次且为 true/false。 |
| `openai-response-input-items` | `after`、`before`、`limit`、`order`、`include`、`include[]` | 分页游标和可选扩展内容由源端管理。 |
| `openai-response-delete` | ID，无额外查询 | 本地清除无法删除供应商持有的响应。 |
| `openai-response-cancel` | ID，无额外查询 | 关闭网关连接不能保证后台任务已取消。 |
| `openai-response-compact` | 原生请求体，无额外查询 | 压缩项含模型私有状态，不能用普通摘要替换。 |
| `gemini-interaction-get` | `stream`、`last_event_id` | 恢复游标必须非空、唯一、不含控制字符，且同时有 `stream=true`。 |
| `gemini-interaction-delete` | ID，无额外查询 | 删除必须由拥有该交互的上游执行。 |
| `gemini-interaction-cancel` | ID，无额外查询 | 必须终止原始交互任务。 |
| `gemini-interaction-auth-tokens` | 原生凭据请求，无额外查询 | 令牌权限和有效期只能由所属服务签发。 |
| `openai-videos` | 原生创建，无额外查询 | 不能把另一个服务的异步视频任务包装为同一资源。 |
| `openai-video-get` | ID，无额外查询 | 依赖原任务进度和所有权。 |
| `openai-video-delete` | ID，无额外查询 | 需要真实删除远端任务或资产。 |
| `openai-video-list` | `after`、`limit`、`order` | 租户列表必须能验证可见范围。缺少归属仓库时拒绝。 |
| `openai-video-content` | ID、`variant` | 变体由供应商提供，网关不合成不存在的资产。 |
| `openai-video-remix` | ID，无额外查询 | 依赖原始视频输入和编辑权限。 |
| `veo-videos` | 原生创建，无额外查询 | 与 OpenAI 视频任务模型、轮询及交付契约不同。 |
| `veo-video-get` | `operations/{id}` 或 `models/{model}/operations/{id}` | 只接受固定资源路径结构，禁止任意 URL、路径穿越和带点的任务 ID。 |
| `typesafe-systemone` | `state` 为字符串、对象或数组，`questions` 为非空对象，`stream` 只能关闭，multipart 首部件为 `request` | 独立问答契约。两种 `typesafe-danger-zone-*` 选项头只能各有一个 true。其余供应商字段原样交给上游。 |
| `cloudflare-clairic` | 非空 `fields`，至少有 `state/images/documents` 之一，`state` 为字符串，`stream` 只能关闭 | 仅内联媒体，单项最多 4 MiB，图和文档合计最多 32，整个请求最多 16 MiB。PDF 实际页数由上游判定。 |
| `s3-audio-upload` | 原生上传、受控对象和存储配置，无跨模型生成参数 | 对象路径、分片、归属和签名由存储路径校验。不能把其他供应商的文件 ID 当作 S3 对象。 |

历史 Imagen、旧视频和 Veo 兼容服务仍保留本地测试，不能从模拟通过推断已退役的公网接口仍可用。

## 共享校验

- **资源隔离。** [共享凭证路径](../src/kernel/src/protocol/model/media.rs)检查 `previous_response_id`、`previous_request_id`、`previous_interaction_id`、`comparison_response_id`、`encrypted_edit_state`、`continuationToken`、`cachedContent`、`conversation`、`environment`、`environment_id`、`container`、`container_id`、`file_id`、`file_ids`、`fileUri`、`vector_store_ids`、`item_reference` 等引用。非空引用需要明确的宿主授权。函数参数、函数返回的应用数据和用户 Schema 不按资源路径改写。
- **媒体。** `file_id` 不能跨供应商复用，`gs:` 不能直接用于非 Google 目标。`image_url` 和 `file_id`、`inlineData` 和 `fileData` 等来源必须唯一。Chat 音频输出到其他协议、Responses 的非共享音频输入、供应商专属视频块、Messages 的音视频、不可保留的 `detail`、`filename`、文档类型、引用与变换指令，会在目标编码阶段受限。没有授权取件路径时不会下载远端文件。转 Gemini 时缺显式 MIME、携带文件名或非自动图片细节也会报错。
- **计数。** `countTokens` 的 `contents` 和 `generateContentRequest/generate_content_request` 互斥，嵌套模型应与 URL 一致。Google 两种包装键不能并存。跨协议计数移除不参与计数的生成设置和缓存断点。对应上游没有官方计数端点时需配置本地分词器。
- **严格计量。** [计量准入](../src/kernel/src/protocol/metering.rs)另行检查实际出站模型、输出上限、工具、模态、用量和收费能力。未定价服务等级、托管工具、缺少可信用量的流式生成与不支持的多模态价格不能只靠转换放行。Chat 上游流式计量需要 `stream_options.include_usage:true`。未取得用量时不会从本地截断文本或音频大小反推账单。
- **响应端状态。** 将可见摘要偏好转给目标，不代表其他协议可以回放签名或加密思考。签名、加密块、私有引用、无法校验的 token 或媒体可能在读取上游响应时触发独立错误。网关本地停止后上游可能继续生成，结算仍取供应商用量。
- **协议范围。** 五种文本生成适配器可两两转换。其他操作只允许同类原生转发与[明确登记的方向](../src/kernel/src/protocol/operations/mod.rs)。没有登记的配对会在路由或操作检查阶段拒绝，增加参数不会启用该配对。

## 转换字段索引

以下从 Rust 请求入口的字段检查提取。键在表内表示进入后续类型和语义校验，并不保证所有值、模型和目标都能使用。表外顶层字段在严格解码时会被拒绝，默认文本转换先按[共享字段表](../src/kernel/src/protocol/request_fields.rs)筛选。原生透传、计数、网关预处理和单独的操作端点各有自己的规则。

| 转换入口 | 识别的请求键 |
| --- | --- |
| [openai](../src/kernel/src/protocol/openai/request.rs) | `model`、`messages`、`stream`、`max_tokens`、`max_completion_tokens`、`temperature`、`top_p`、`stop`、`tools`、`tool_choice`、`stream_options`、`response_format`、`verbosity`、`parallel_tool_calls`、`metadata`、`safety_identifier`、`user`、`service_tier`、`prompt_cache_key`、`prompt_cache_options`、`prompt_cache_retention`、`moderation`、`functions`、`function_call`、`n`、`store`、`seed`、`frequency_penalty`、`presence_penalty`、`modalities`、`audio`、`web_search_options`、`prediction`、`logit_bias`、`logprobs`、`top_logprobs`、`thinking`、`reasoning_effort`、`reasoning_split`、`enable_thinking`、`thinking_budget`、`reasoning` |
| [openai-responses](../src/kernel/src/protocol/responses/request.rs) | `model`、`input`、`instructions`、`max_output_tokens`、`stream`、`temperature`、`top_p`、`tools`、`tool_choice`、`parallel_tool_calls`、`text`、`store`、`background`、`max_tool_calls`、`previous_response_id`、`conversation`、`prompt`、`storage_routing`、`context_management`、`image`、`include`、`truncation`、`top_logprobs`、`metadata`、`safety_identifier`、`user`、`service_tier`、`prompt_cache_key`、`prompt_cache_options`、`prompt_cache_retention`、`moderation`、`stream_options`、`reasoning` |
| [anthropic](../src/kernel/src/protocol/anthropic/request.rs) | `model`、`messages`、`system`、`max_tokens`、`stream`、`temperature`、`top_p`、`top_k`、`stop_sequences`、`tools`、`tool_choice`、`thinking`、`output_config`、`metadata`、`service_tier`、`cache_control`、`safeguards`、`speed`、`container`、`diagnostics`、`inference_geo` |
| [gemini](../src/kernel/src/protocol/gemini/request.rs) | `model`、`contents`、`systemInstruction`、`generationConfig`、`safetySettings`、`labels`、`cacheControl`、`continuationToken`、`cachedContent`、`serviceTier`、`store`、`tools`、`toolConfig`、`stream` |
| [generationConfig](../src/kernel/src/protocol/gemini/request.rs) | `maxOutputTokens`、`temperature`、`topP`、`topK`、`seed`、`enableEnhancedCivicAnswers`、`enableAffectiveDialog`、`mediaResolution`、`frequencyPenalty`、`presencePenalty`、`responseModalities`、`responseFormat`、`responseLogprobs`、`logprobs`、`stopSequences`、`candidateCount`、`thinkingConfig`、`responseMimeType`、`responseSchema`、`responseJsonSchema` |
| [gemini-interactions](../src/kernel/src/protocol/interactions/request.rs) | `model`、`input`、`system_instruction`、`generation_config`、`response_format`、`response_modalities`、`response_mime_type`、`safety_settings`、`labels`、`cache_control`、`service_tier`、`tools`、`stream`、`store`、`background`、`previous_interaction_id` |
| [generation_config](../src/kernel/src/protocol/interactions/request.rs) | `max_output_tokens`、`temperature`、`top_p`、`seed`、`thinking_level`、`thinking_summaries`、`stream_function_call_arguments`、`stop_sequences`、`tool_choice` |
| [openai-images](../src/kernel/src/protocol/operations/convert.rs) | `model`、`prompt`、`n`、`size`、`response_format`、`output_format`、`quality`、`moderation`、`partial_images`、`stream`、`background`、`store` |
| [openai-image-edits](../src/kernel/src/protocol/operations/convert.rs) | `model`、`prompt`、`images`、`n`、`size`、`response_format`、`stream`、`background`、`output_format`、`partial_images`、`store`、`quality`、`moderation` |
| [openai-speech → gemini-speech](../src/kernel/src/protocol/operations/speech_options.rs) | `model`、`input`、`voice`、`response_format`、`instructions`、`speed`、`sample_rate`、`stream_format`、`stream` |
| [openai-embeddings → cohere-embeddings](../src/kernel/src/protocol/operations/convert.rs) | `model`、`input`、`encoding_format`、`input_type`、`dimensions` |
| [openai-embeddings → dashscope-embeddings](../src/kernel/src/protocol/operations/dashscope_retrieval.rs) | `model`、`input`、`encoding_format`、`dimensions` |
| [cohere-rerank → dashscope-rerank](../src/kernel/src/protocol/operations/dashscope_retrieval.rs) | `model`、`query`、`documents`、`top_n`、`return_documents`、`priority`、`relevant_spans`、`max_tokens_per_doc` |

其他检查入口见[通用生成选项](../src/kernel/src/protocol/generation.rs)、[工具、缓存与结构化输出](../src/kernel/src/protocol/request_support.rs)、[推理](../src/kernel/src/protocol/reasoning.rs)、[共享资源与媒体](../src/kernel/src/protocol/model/media.rs)、[语音桥](../src/kernel/src/protocol/operations/speech_ws.rs)、[WebSocket 设置](../src/kernel/src/protocol/realtime/conversion/settings.rs)、[网关本地停止](../src/gateway_runtime/src/gateway/engine/stop_sequences.rs)和[操作响应处理](../src/gateway_runtime/src/gateway/engine/operations.rs)。

## 验证

### 首轮宽松转换回归记录

后续新增的转换矩阵、单协议构建和 release 基准结果见[最新验证](protocol-loose-errors.md#验证)。

- Rust 工作区运行 `cargo test --locked --offline --workspace --all-features --no-fail-fast -- --test-threads=3`，1,403 项通过，0 失败。默认忽略 9 项，包括 6 项手动性能测试和 3 个由父测试调用的崩溃恢复子进程入口。本轮未另跑手动性能测试。内核无默认特性及单独启用 OpenAI、Anthropic、Gemini、Cloudflare、TypeSafe 的六组编译检查均通过，精简构建有未使用代码警告。
- [网关测试](../src/embed/tests/conformance.rs)覆盖五种文本协议之间的 20 个跨协议方向和 5 个原生方向，分别检查 JSON、SSE、普通函数和并行调用。测试还验证本地停止词、权限、模型差异和禁止派发的请求。
- [客户端](../src/kernel/tests/session.rs)、[服务端工具](../src/core/tests/server_tools.rs)、[远端计数](../src/kernel/tests/counting.rs)、[图片语音和检索](../src/kernel/tests/operations.rs)与[实时会话](../src/kernel/tests/realtime_conversion.rs)分别检查具体目标上的保留项、降级项或硬性限制。
- 精简构建通过 160 项无默认特性测试、207 项 OpenAI 测试、184 项 Anthropic 测试、227 项 Gemini 测试。CLI 验证通过 24 份现有配置和一份开启严格模式的配置。协议样本、共享边界和 80 项 CI 脚本测试通过。测试使用本机模拟上游，未调用真实供应商。

### 上一轮严格模式审计

- Rust 工作区使用 `cargo test --locked --offline --workspace --all-features --no-fail-fast -- --test-threads=3`，1,394 项通过，0 失败。默认忽略 9 项，其中 6 项 release 性能测试另跑通过，3 项是由崩溃恢复父测试调用的子进程入口。
- Rust 内核、嵌入客户端和 FFI 精简构建分别通过 157 项（无默认特性）、203 项（OpenAI）、181 项（Anthropic）和 224 项（Gemini）。内核另做无默认特性及单独启用 OpenAI、Anthropic、Gemini、Cloudflare、TypeSafe 的六组编译检查。精简构建有未使用代码警告。
- [参数与拒绝用例](../src/kernel/tests/parameters.rs)、[网关 JSON 和 SSE](../src/embed/tests/conformance.rs)、[语音桥](../src/kernel/tests/speech_bridge.rs)、[原生语音流](../src/kernel/tests/speech_streaming.rs)、[实时转换](../src/kernel/tests/realtime_conversion.rs)、[检索](../src/kernel/tests/dashscope_operations.rs)和[资源查询](../src/kernel/tests/operations.rs)覆盖正反例。音频测试使用 24 kHz、50 毫秒的本地单声道静音样本。运行测试无需安装音频编码器。
- 协议样本和共享实现边界检查通过，CI 脚本的 80 项单元测试、24 份示例配置检查和 `git diff --check` 通过。验证采用离线用例和本机模拟上游，没有向真实供应商发起付费调用。
- Rust 使用方若穷举匹配，需覆盖新增的 `Content::CacheBreakpoint` 以及语音输出 `Srt`、`Vtt`、`Mp3`、`Opus` 和 `GeminiConverted`。手动创建压缩语音会话时用 `Session::for_request`，以启用帧和时长检查。

# 宽松模式下仍会报错的参数

本次按[项目登记的 46 个协议](protocol-recheck-2026-12-23.md#逐项对照)复查网关本地行为。默认配置为 `strict_protocol_conversion = false`。先看实际选中的上游，再看下表。相同协议通常透传，未注册的转换方向在路由阶段就会失败。直接调用单个编解码器仍按[严格规则](protocol-parameter-errors.md)校验。

[文本生成](#文本生成) · [图像](#图像) · [语音](#语音) · [向量与重排](#向量与重排) · [实时会话](#实时会话) · [原生资源与专用操作](#原生资源与专用操作) · [共同边界](#共同边界) · [验证](#验证)

表中以请求阶段为主。已标明的响应和会话错误发生在上游返回后。调用方显式配置的字段过滤、钩子和自定义协议可能另有限制。通过本地转换不保证供应商接受某个模型、账户或参数组合。

## 文本生成

五个协议互转，共 20 个方向。[请求转换](../src/kernel/src/protocol/compatibility/request.rs)和[历史消息处理](../src/kernel/src/protocol/compatibility/history.rs)只清理已识别的位置。未知顶层扩展不会被转发。不会按同名参数清理用户 Schema、函数实参或任意 JSON 结果。前台请求的 `store:true` 按无状态处理，支持的目标收到 `store:false`，其他目标省略该项。没有可供后续查询或续写的存储承诺。需要持久化时使用已授权的原生路由。

### `openai` · Chat Completions

| 仍会直接失败的参数 | 原因和可用的降级 |
| --- | --- |
| `max_tokens`、`max_completion_tokens` 为零、负数、非整数，或转 Responses 的有效值小于 16 | 上限必须有效。多个有效值取最小值，不能为了满足目标最低值替调用方提高额度。 |
| `modalities` 只有音频，或 `messages[].audio.id` 没有可用正文和转写 | 文本路由无法交付音频或读取远端音频。含文本的混合输出只保留文本，有 `transcript` 的历史音频可回放为文本。 |
| `functions` 与 `tools`、`function_call` 与新选择或同轮 `tool_calls` 冲突，结果缺少可匹配的调用 | 两种身份或执行意图不唯一，不能猜测结果属于谁。 |
| `tool_choice`、`allowed_tools` 指向不存在的函数或目标不能执行的必选工具 | 无法兑现指定的执行对象。禁止工具时不会启用搜索。选中 Sonnet 5.6 后，已声明的指定函数缩小为唯一候选再改为自动选择，`required` 也尽力改为自动，不保证调用。 |
| `messages[].content` 中的 `video_url`、目标无法表示的音视频、无法移交的文件 ID、角色错误或重复的 `refusal` | 无可用载荷、角色错误或缺少共同媒体格式。见共同边界。 |
| `moderation` 转向缺少对应审核能力的目标 | 无法保证原审核模型和拦截策略。两个 OpenAI 文本接口之间可保留可表示的配置。 |

`n>1` 只生成一条。跳过不支持的 `prediction`、`logit_bias`、采样选项、消息名称和私有推理数据。单独给出 `top_logprobs` 时启用概率，最多 20 个，显式关闭时去掉候选数。无对应概率能力的目标省略两项。缓存、调度、元数据和展示设置按目标保留。实时计量等独立检查见文末。

### `openai-responses`

| 仍会直接失败的参数 | 原因和可用的降级 |
| --- | --- |
| `previous_response_id`、`conversation`、`prompt`、`input[].type=item_reference` 和其他未解析的服务端历史 | 引用本身没有提供提示内容、会话或工具结果。应传实际输入，或使用原服务。 |
| `background:true` | 客户端需要异步任务、状态和取回接口，不能只返回一段同步文本。前台可忽略 `background_options`、`storage_routing`，非流式可忽略 `stream_options`。 |
| `input[].type=reasoning` 带未完成状态及非空摘要、无法解析的摘要项 | 不能把未完成记录当成已完成推理。跳过只有密文或空摘要的历史项，保留可读摘要及回答，转 Interactions 时省去不可表示的思考块。 |
| `input[].type=function_call_output` 缺少 `call_id`、不可表示的结果块，或必须回放的托管工具记录 | 没有可关联的调用或执行上下文。纯文本结果列表按顺序拼接，保留原调用 ID。 |
| `max_output_tokens` 不合法、`max_tool_calls` 不为正整数、必选托管工具或不能保留的调用限制 | 不能增加预算或移除工具权限限制。可选的受限搜索会整体跳过，不能变成无限制搜索。 |
| `text.format` 结构非法或目标不能表示，`moderation` 需要目标没有的审核能力 | 无法保证结构或审核契约。普通 JSON 输出已有本地校验路径。 |

`reasoning.summary` 优先于旧的 `generate_summary`。去掉不支持的摘要粒度、预热和缓存比较提示、`include` 扩展、截断和上下文压缩偏好。历史项的 `phase`、时间和元数据不会覆盖正文。可选的代码执行、文件搜索等没有目标能力时省略，仍保留普通函数。

### `anthropic` · Messages

| 仍会直接失败的参数 | 原因和可用的降级 |
| --- | --- |
| 生效的 `safeguards`，限定地域的 `inference_geo` | 网关无法执行原权限分类或承诺推理地点。明确关闭的 safeguards 和 `global` 可省略。 |
| `container`、必选的 `mcp_servers`、`tool_reference`、`tool_search_tool_result`、未展开的服务端工具结果 | 依赖远端执行环境、凭证或未提供的工具定义。可选 MCP 声明省略，不转发其凭证。带完整定义的延迟加载函数可直接使用。 |
| 强制搜索或抓取带无法保留的 `max_uses`、`blocked_domains`、`allowed_domains` 等限制 | 不能扩大网络访问范围。可选且受限的工具整体省略，能映射到 Responses 的域名白名单保留。 |
| `thinking.budget_tokens` 非正或结构错误、`max_tokens` 非正 | 需要有意义的预算。正数思考预算过小或挤占全部输出时近似为努力档位，保留输出上限。普通跨协议请求缺少 `max_tokens` 可在源解码时临时补值，要求显式上限的入口仍须提供。 |
| `content[].source` 无效、文档 `transformations` 要求实际变换、工具结果中的不可转换媒体或引用 | 不能猜测原始内容或伪造处理结果。文档 `context` 放到原文档前，跳过不支持的缓存和引用开关。 |
| 以 Sonnet 5.6 为目标且最后一轮是 assistant 预填，或目标版本禁止该角色使用相应内容块 | 移动或删除预填会改变生成语义。采样提示、手动思考及工具选择可在选定模型后调整。 |

`diagnostics`、`speed`、不支持的 `top_k`、思考展示提示、私有签名和遮蔽块可以省略。不会解密或重建隐藏内容。使用共享凭证时仍受资源归属检查。

### `gemini` · GenerateContent

| 仍会直接失败的参数 | 原因和可用的降级 |
| --- | --- |
| `cachedContent`、`continuationToken` 及对应蛇形别名 | 缓存中可能有正文，令牌可能关联已有执行。缺少实际内容时不能重新生成同一轮。 |
| `safetySettings` 跨出 Google、类别重复或阈值不支持，`BLOCK_NONE` 直接转 Interactions，`cacheControl: OFF` 转到无对应控制的目标 | 安全决策、是否评分和禁写缓存不能靠忽略完成。相同能力的 Google 目标保留对应设置。 |
| `generationConfig.responseFormat`、`responseModalities` 只有非文本输出，MIME 与 Schema 不可表示 | 文本路由没有媒体交付契约。混合输出优先文本。新格式内有 Schema 时优先使用，否则保留旧 Schema，旧字段同时提供时优先 `responseJsonSchema`。 |
| `contents[].parts` 同时给出 `fileData` 和 `inlineData`、缺少有效 MIME 或数据、不可移交的 `fileUri`、沙箱执行历史等 | 无法确定实际输入或重放提供商状态。跳过 `partMetadata`、显示名和分辨率偏好。 |
| `toolConfig.functionCallingConfig` 指定无效函数，`functionResponse` 无法和调用匹配 | 不能制造调用身份或放宽允许的函数集合。自动模式可省略无等价能力的托管工具。 |

正数 `candidateCount` 缩减到一条。跳过不支持的 `responseLogprobs`、`logprobs`、`mediaResolution`、情感与展示设置。跨 Google 协议尽量保留标签、种子和安全配置。转 Interactions 时正数 `thinkingBudget` 按档位近似。

### `gemini-interactions`

| 仍会直接失败的参数 | 原因和可用的降级 |
| --- | --- |
| `previous_interaction_id`、`continuation_token`、`background:true` | 依赖已存储的执行、恢复或异步生命周期。前台跨协议允许省略 `store`，也可把请求存储降为无状态。共享凭证原生调用仍要求显式 `store:false`。 |
| `agent`、`agent_config`、`environment`、`environment_id`、`webhook_config` | 需要真实代理环境、回调或权限。忽略会把指定任务替换成一次普通生成。 |
| `input` 混用步骤和散装内容、无调用 ID 的 `function_result`、不可转换的媒体列表或服务端步骤 | 步骤顺序、调用和结果必须能关联。文本列表可合并，正文字符串可包装成文本块，跳过步骤时间和附加元数据。 |
| `response_format`、`response_modalities` 无文本选项，或目标不接受的结构化格式 | 多项中能选文本时优先文本，忽略无关的图像、语音和视频偏好。 |
| `safety_settings[].method=severity` 转 GenerateContent，以及无法映射的安全分类、阈值或禁写缓存 | 严重程度和概率不能互换。未映射的展示、采样和函数参数流式偏好可省略。 |

## 图像

[媒体与检索的宽松处理](../src/kernel/src/protocol/operations/compatibility.rs)只在[已登记的方向](../src/kernel/src/protocol/operations/mod.rs)生效。图像生成支持 OpenAI、Gemini、Imagen 互转，编辑仅支持 OpenAI 和 Gemini 互转。

| 协议 | 仍会直接失败的参数 | 原因和已实现的降级 |
| --- | --- | --- |
| `openai-images` | `prompt` 无内容，`n` 非正或非整数，`stream:true`，非默认 `moderation` | 需要有效提示、至少一张图及可执行的审核策略。单次转换不能提供渐进帧。正数结果数转 Gemini 最多 1，转 Imagen 最多 8。非流式省略 `partial_images`。 |
| `openai-images` | 不能识别的 `size`、`output_format`、`response_format`，保留透明通道时指定 JPEG，动画和 SVG 等独立交付要求 | 不伪造图片编码或时间轴。有效尺寸没有匹配时用目标默认值，省略不支持的背景、风格、质量、压缩、推理、存储和追踪设置。请求 URL 时降为 `b64_json`。不支持的 WebP 或发往 Imagen 的编码偏好按实际 `output_format` 返回。 |
| `openai-image-edits` | 上述生成限制，另有 `mask`、`markup`、`file_id`、`previous_request_id`、`encrypted_edit_state`、非内联 `images[].image_url`、缺失或超过 16 张输入 | 遮罩、选区和原图不能省略。无取件或历史解析能力。multipart 只接收 PNG、JPEG、WebP，重复文本字段、额外文件仍拒绝。可忽略 `input_fidelity` 等提示，最多返回 1 张。 |
| `gemini-images` | 多轮或非 user 的 `contents`、缺少图片输出要求、无法还原的交错编辑提示、不匹配的模态、非内联 `responseFormat.image.delivery` 或无法提供的 MIME | 目标只接受单次提示或内联编辑。新版 `responseFormat.image` 优先。无法精确映射时去掉 `aspectRatio`、`imageSize` 和不支持的背景。省略私有签名、采样和显示元数据。 |
| `imagen-images` | 非单项 `instances`、缺少 `prompt`、`sampleCount` 非正或非整数，未映射的输入、负面提示、安全和远端存储控制 | 多实例不能合并为同一张图，安全和实际输入不能省略。数量受目标上限约束，省略 `seed`、增强、语言、宽高比、尺寸及附加诊断提示。 |

收到上游结果后，若没有图像、交付的字节不符合保留的 MIME 约束或只有不可取回的远程资源，响应仍会失败。网关不上传或下载资产来模拟 URL。

## 语音

| 协议 | 仍会直接失败的参数 | 原因和已实现的降级 |
| --- | --- | --- |
| `openai-speech` → Gemini | 显式 `response_format=mp3/opus/aac/flac`、`stream:true`、`stream_format=sse`、不支持的 `sample_rate` | 该桥只产生 PCM16 或 WAV，无法交付指定的压缩字节或事件流。未指定格式时返回 WAV，8、16、24、48 kHz 可本地转换。省略没有映射的正数语速与风格提示。 |
| `openai-speech` → Gemini 或 CosyVoice | 缺少或非字符串 `voice`、未配置对应关系的 OpenAI 内置音色、映射表中不存在的名称、空 `input` 或超长输入 | 跨供应商不能猜测音色身份。可使用目标音色 ID 或路由的 `operation_defaults.voices`。 |
| `gemini-speech` → OpenAI 或 CosyVoice | 非单 user 回合、混合模态、`multiSpeakerVoiceConfig`、无效 `voiceConfig`、远程 `delivery`、非支持的编码和采样率 | 需要单一音色及可验证的内联音频。多段文字依次拼接，不能表示的 `speechMetadata.style` 可跳过。PCM 和 WAV 支持 8、16、24、48 kHz，G.711 A-law 和 μ-law 只支持 8 kHz。 |
| `openai-transcriptions` → Paraformer | `response_format=diarized_json`、`stream:true`、缺少或重复 `file`、压缩音频、无采样率的裸 PCM、WAV 声明冲突、非完整样本和超时长 | 不能编造说话人，按实际样本核对时长。支持 JSON、文本、SRT、VTT。宽松模式的 `verbose_json` 提供全文，只有具有真实起止时间的最终句子才进入 `segments`，不补造语言、逐词概率或说话人。 |
| `openai-translations` | 不支持转到 ASR 或 TTS 路由，原生上传仍检查文件和表单边界 | 转录和翻译是不同操作，缺少翻译后端时不能返回原文冒充译文。 |
| `dashscope-asr-ws` | 原生任务的 `parameters.format` 非 PCM、非单声道、`sample_rate` 不在 8、16、24、48 kHz、任务 ID 或初始输入非法、任务中重配 | 原生帧需要明确的字节布局、时长和任务归属。HTTP 上传 WAV 可先拆头，提示、采样、逐词时间戳和不支持的语言偏好可省略。 |
| `dashscope-tts-ws` | 原生任务非 PCM、MP3、Opus，缺少音色或正文、非 PlainText、`enable_ssml:true`、格式和实际帧不符 | 无法验证任务、帧或计量。HTTP 桥可从 PCM 封装 WAV，正数 `speed` 收敛到 0.5–2，非正数、AAC、FLAC、SSE 及不在 8000、16000、22050、24000、44100、48000 Hz 的采样率仍拒绝。 |

见[语音桥与输出封装](../src/kernel/src/protocol/operations/speech_ws.rs)和[网关操作转换](../src/gateway_runtime/src/gateway/engine/operations.rs)。上游未给出可验证的 PCM、字幕时间或任务结束信号时，响应阶段可能失败。

## 向量与重排

| 协议 | 仍会直接失败的参数 | 原因和已实现的降级 |
| --- | --- | --- |
| `openai-embeddings` | `input` 为空、token ID 数组，`encoding_format` 非 float/base64、`dimensions` 不适用 | 跨模型不能按别的分词器还原文本。可本地编码浮点向量，不能自行截断或补齐维度。省略追踪提示。 |
| `cohere-embeddings` | 转入时显式 `input_type` 不在 search_document、search_query、classification、clustering 内，文本超过 96 项或目标模型不支持指定维度 | 缺省时先用路由配置，再用 `search_document`。查询向量应显式选 `search_query`。维度按[模型清单](../src/kernel/src/protocol/operations/embeddings.rs)校验。未登记反向转换。 |
| `dashscope-embeddings` | v1/v2 超过 25 项、v3/v4 超过 10 项、Qwen3.7 文本模型超过 20 项、多模态路径超过一项 | 拆单改变调用和计量，多项融合也改变输出含义。省略不适用的 `input_type`。 |
| `cohere-rerank` | `max_tokens_per_doc`、无有效文本的 `rank_fields`，字段名为空、字段数超过 64 或选中的值无法作为文本 | 缺少同一分词器，不能忽略长度约束。按给定顺序拼接所选文本，去重且不回退到未选择的私有字段。跳过 `priority` 和 `relevant_spans`。 |
| `dashscope-rerank` | 空 `query/documents`、无文本的文档、非正 `top_n`、非布尔 `return_documents` | 必须能关联排序和原文。`top_n` 最多取文档数，请求回填时按索引返回原始文档。上游索引重复、越界或分数非法会在响应阶段失败。 |

## 实时会话

| 协议 | 仍会直接失败的参数或事件 | 原因和已实现的降级 |
| --- | --- | --- |
| `openai-realtime` → Gemini Live | `session.type` 非 realtime、模型不匹配、非空 `turn_detection`、无效编码、非支持的 PCM 采样率、空模态、会话建立后改变有效配置 | 上游 setup 不可变，自动端点不能替代手动提交。PCM16 支持 8、16、24、48 kHz，也支持 G.711。混合音频和文本优先音频。跳过可选的音色、语速、降噪、输入转录及采样和展示提示。 |
| `openai-realtime` → Gemini Live | 强制 `tool_choice`、要求严格校验的函数、`previous_item_id` 历史插入、`conversation` 非 auto、重叠请求、修改本轮上限或已发音频、取消错误的响应 | 不能承诺严格执行、撤回音频或创建独立会话。自动模式可省略 MCP 声明。 |
| `gemini-live` → Realtime | 重复 setup、模型不符、`automaticActivityDetection.disabled` 没有显式为 true、`sessionResumption`、非正候选数或输出上限 | 必须能标记回合边界并使用实际会话。正数多候选收敛成 1，混合输出优先音频。可忽略语音和转写偏好、采样、思考设置以及独立的不可映射托管工具组。 |
| `gemini-live` → Realtime | 无 `activityStart` 的音频、`audioStreamEnd:true`、混合输入、非 user 历史、工具 Schema 冲突、未完整返回 `functionResponses` | 暂停不等于结束，工具结果必须属于尚未完成的调用。 |
| `openai-responses-ws` | 无效流 ID、关联错误、严格计量下无法逐流核算的并发请求 | 原生响应流需要可靠的响应与用量归属。 |
| `openai-live` | 未授权的会话、回放、分支和资源关联 | 只走原生会话，网关不能假造状态。 |
| `gemini-live-interactions` | 不匹配的交互握手、模型、会话和持久化权限 | 使用独立原生会话，旧 Live 的 setup 不能恢复该交互。 |
| `openai-realtime-calls` | multipart 缺少有效 `sdp`、重复或额外部件、`session.type` 非 realtime、无固定模型 | WebRTC 协商需要原始 SDP 和受控模型。 |

## 原生资源与专用操作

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

## 共同边界

- **请求合法性**。重复 JSON 键、无法解析的字段类型、非法枚举、空的必需输入、非正上限、越界参数、无效 Schema 和超过大小限制的请求仍可能在解码阶段失败。不同名称的正整数上限可取最小值，但重复原始键或冲突的 Google 别名会在规范化时拒绝。普通文本转换可跳过未知顶层提示，媒体、实时帧和原生资源接口按各自的字段表检查。
- **角色与工具**。Google 不能把会话中途的系统指令提升到会话起点，历史调用必须能关联到结果。没有目标能力时仅跳过可选工具。必须执行的托管工具、未获得许可的共享凭证搜索、服务端工具与托管工具混用仍会拒绝。HTTP 网关有串行工具和停止词处理，直接编码请求不具备这些步骤。
- **媒体与引用**。缺失或同时提供多个来源、无效 base64、错误 MIME 和无法移交的资源 ID 会失败。转 Google 时已知的图片和文档 URL 后缀可提供 MIME 提示，不读取查询串、不抓取内容。无法判断类型的 URL 仍需调用方提供有效输入。Messages 不接受音视频，Chat 不接受必须由网关下载的文档，非 Google 目标不能直接使用 `gs:`。文件名与 `detail` 无法传递时可移除，不删除文件内容。
- **共享资源**。[归属检查](../src/kernel/src/protocol/model/media.rs)另行校验 `file_id`、`file_ids`、`fileUri`、`vector_store_ids`、`container_id`、`comparison_response_id`、`previous_request_id`、历史和缓存引用等。是否能省去某个提示，不决定调用方是否有权使用相关资源。
- **计数和计量**。`countTokens` 的 `contents` 和 `generateContentRequest` 互斥，包装键不能重复，嵌套模型须与路径匹配。没有计数端点时须有可用的本地分词器。显式输出限额、上下文和停止词边界、账户权限、可计费模态与价格、流式最终用量受独立检查。不能用本地截断后的文本、音频长度或估算值替代实际账单。
- **响应错误**。供应商拒绝、无效帧、媒体编码不符、上游给出多个无法关联的结果、缺少可信终态或用量等均可能在派发后发生。转换时降级不会为补足候选、模拟资产或规避错误而重复请求。

## 验证

- [新增回归测试](../src/kernel/tests/loose_conversion.rs)中，41 组来源参数分别发往另外 4 个协议，共 164 次文本转换。其他用例逐项检查转换前后的正文、Schema、工具权限、模型限制、媒体和检索结果。另有[网关 JSON 和 SSE](../src/embed/tests/conformance.rs)、[共享凭证](../src/embed/tests/interactions.rs)、[媒体收发](../src/embed/tests/multimodal.rs)、[实时转换](../src/kernel/tests/realtime_conversion.rs)和[语音桥](../src/kernel/tests/speech_bridge.rs)测试。
- Rust 工作区执行 `cargo test --locked --offline --workspace --all-features --no-fail-fast -- --test-threads=3`，通过 1,422 项，失败 0 项。默认忽略 9 项中的 6 项 release 基准单独运行通过。其余 3 个入口由语音、用量、视频的进程退出恢复测试启动，三个父测试均通过。
- 内核、嵌入客户端和 FFI 的四组精简测试分别通过 161 项（无默认特性）、208 项（OpenAI）、185 项（Anthropic）、228 项（Gemini）。内核的无默认特性及五种单独协议特性共 6 组编译检查通过。部分精简构建仍有未使用代码警告。
- 协议样例、共享边界、80 项 CI 脚本测试和 Git 空白检查通过。按项目协议表核对，本页覆盖全部 46 个名称。测试使用本地样例和模拟上游，未向真实供应商发请求。
